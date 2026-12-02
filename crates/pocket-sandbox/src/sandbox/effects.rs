use super::{COMMIT_ATTEMPTS, Common, Inner, Process, Slot, unsupported};
use crate::{Budget, EffectRecord, OutboxEntry};
use crate::{FetchRequest, FetchResponse};
use pocket_abi::{
  Body, Effect, Errno, Json, RecoveryAction, RecoveryIssue, Reply, Request, ResponseMode,
  SysError, SysResult, TransactionOutcome, lock,
};
use pocket_contracts::VmBuffer;
use pocket_store::base64;
use pocket_store::{
  Delivery, HeldCall, Manifest, MountVersion, ProcessImage, delivery_key,
};
use std::collections::BTreeMap;
use std::sync::Arc;

use pocket_vfs::{Staged, Txn, Version};
use serde_json::Value;

/// The tool name of an outbox entry that is a fetch.
pub(super) const FETCH_TOOL: &str = "fetch";

impl Common {
  /// Adds `record`, an `Immediate` effect, to the effects no generation has
  /// taken in yet, [absorbed](EffectRecord::absorb) into the last one if
  /// that's the same effect and no generation or draft has it yet. With
  /// `refuse`, a record the sandbox's budget has no room for is refused
  /// with `EAGAIN`, for an effect not yet acted on; otherwise it's counted
  /// whatever the limit, since the effect has happened.
  pub(super) fn record_effect(
    &mut self,
    record: EffectRecord,
    budget: &Budget,
    refuse: bool,
  ) -> SysResult<()> {
    if refuse {
      let record = VmBuffer::new(budget, record).map_err(log_full)?;
      self.keep_effect(record);
    } else {
      self.keep_effect(VmBuffer::kept(budget, record));
    }
    Ok(())
  }

  /// Adds `record`, already charged, as [`record_effect`](Self::record_effect)
  /// does.
  pub(super) fn keep_effect(&mut self, record: VmBuffer<EffectRecord>) {
    self.interrupted |= record.effect.interrupts();
    if self.effects.len() + self.taken > self.sealed
      && let Some(last) = self.effects.last_mut()
      && last.update(|last| last.absorb(&record))
    {
      return;
    }
    self.effects.push(record);
  }

  /// Lets go of the effects a generation took in, the first `end` of every
  /// record this sandbox has kept, and of what they held against the budget.
  fn forget_effects(&mut self, end: usize) {
    let count = end.saturating_sub(self.taken).min(self.effects.len());
    if count == 0 {
      return;
    }
    self.effects.drain(..count);
    self.taken += count;
    if self.effects.capacity() > 2 * self.effects.len() {
      self.effects.shrink_to_fit();
    }
  }
}

/// What an effect that doesn't fit gets: the sandbox's budget is full, and
/// a commit, which moves the effects it records out of memory, makes room.
pub(super) fn log_full(mut error: SysError) -> SysError {
  error
    .message
    .push_str("; a commit moves the effects it records out of memory and makes room");
  error
}

/// Why a checkpoint can't commit: `path` moved from the version its program
/// saw to `current`. Rebasing would save the program's heap with files it
/// never saw, and resuming it would carry on against them.
fn moved_under_checkpoint(
  path: &str,
  base: Option<&Version>,
  current: &Version,
) -> SysError {
  let base = base.map_or_else(|| "nothing".to_owned(), Version::to_string);
  SysError::new(
    Errno::Estale,
    format!(
      "a checkpoint can't rebase: {path} moved from {base} to {current} since its \
       program saw it, so commit the files without the checkpoint or check out \
       the new head first"
    ),
  )
}

/// Why a draft can't be taken: `path` moved from the version its program
/// saw to `current`, for the same reason as [`moved_under_checkpoint`].
pub(super) fn moved_under_draft(
  path: &str,
  base: Option<&Version>,
  current: &Version,
) -> SysError {
  let base = base.map_or_else(|| "nothing".to_owned(), Version::to_string);
  SysError::new(
    Errno::Estale,
    format!(
      "a draft can't rebase: {path} moved from {base} to {current} since its \
       program saw it, so check out the new head first"
    ),
  )
}

/// What happened to one outbox entry when it was sent.
enum Published {
  Delivered,
  /// It didn't go through, and may if sent again.
  Retry(SysError),
  /// The receiver refused the request itself, so sending it again would be
  /// refused again.
  Rejected(SysError),
}

/// Sorts the status a staged fetch got. 2xx and 3xx are delivered. A 5xx, and
/// the 4xx that say to try again (408 Request Timeout, 425 Too Early, 429
/// Too Many Requests), are retried. So are the 4xx that may not be the
/// request's fault: 401 Unauthorized and 403 Forbidden, since a host adds the
/// credentials and can fix them, and 409 Conflict, which a receiver that
/// honors idempotency keys answers while a request with the same key is
/// still in progress. Any other 4xx means the request is wrong, and is
/// rejected for good.
fn classify(status: u16) -> Published {
  match status {
    401 | 403 | 408 | 409 | 425 | 429 | 500.. => Published::Retry(SysError::io(format!(
      "delivery failed with status {status}"
    ))),
    400..=499 => Published::Rejected(SysError::invalid(format!(
      "delivery rejected with status {status}"
    ))),
    _ => Published::Delivered,
  }
}

impl Inner {
  /// Stages every mount, and records what each one staged with the
  /// manifests. The working trees reuse what they staged if this commit
  /// fails and they stage again, however much later that is, so it's kept
  /// until a commit, checkout or rollback lets go of it.
  pub(super) async fn stage_mounts(
    &self,
    mounted: &[(String, Arc<dyn Txn>)],
  ) -> SysResult<Vec<Option<Staged>>> {
    let mut staged = Vec::with_capacity(mounted.len());
    let mut versions = Vec::with_capacity(mounted.len());
    for (path, txn) in mounted {
      let stage = match txn.stage().await {
        Ok(stage) => stage,
        Err(error) => {
          // The mounts staged so far stay staged, so keep them too.
          let _ = self.world.manifests.staged(versions).await;
          return Err(error);
        }
      };
      if let Some(stage) = &stage {
        versions.push((path.clone(), stage.next.clone()));
      }
      staged.push(stage);
    }
    self.world.manifests.staged(versions).await?;
    Ok(staged)
  }

  /// Commits the files, held calls and outbox as a new generation, and with
  /// `images`, the processes' engines too: a checkpoint.
  ///
  /// If another commit landed first, a files-only commit rebases each mount
  /// onto it. A checkpoint never does: its images belong with exactly the
  /// files their programs saw, so if any versioned mount moved, it fails
  /// with `ESTALE` and leaves the log as it was.
  pub(super) async fn commit(&self, images: Vec<ProcessImage>) -> SysResult<Manifest> {
    let _persistence = self.world.persistence.lock().await;
    let mounted = self.world.vfs.mounted();
    let staged = self.stage_mounts(&mounted).await?;
    let kernel = if images.is_empty() {
      None
    } else {
      Some(self.capture_kernel().await?)
    };
    let outbox = self.common().outbox();
    let (recorded, unrecorded) = self.unrecorded();
    let parked: Vec<HeldCall> = self.world.held();

    for _ in 0..COMMIT_ATTEMPTS {
      let head = self.world.manifests.head().await?;
      let previous = head.as_ref().map(|manifest| manifest.generation);
      let mut mounts = Vec::with_capacity(mounted.len());
      for ((path, txn), staged) in mounted.iter().zip(&staged) {
        let current = head.as_ref().and_then(|head| head.version(path));
        // A mount whose last commit rebased while a guest wrote what
        // conflicts with the other side, or a Git mount whose last commit
        // rebased while a guest wrote anything, keeps what it staged, or its
        // older base, as its base until a files-only commit rebases those
        // writes (see `Txn::adopt`), so a checkpoint refuses until then even
        // if nothing has moved since. Accepting a base the
        // head merely descends from wouldn't be sound: the head holds the
        // other side's changes, which the images never saw.
        if !images.is_empty() && !txn.caps().is_transient() {
          let base = match staged {
            Some(staged) => staged.base.clone(),
            None => txn.base(),
          };
          if let Some(current) = current
            && Some(current) != base.as_ref()
          {
            return Err(moved_under_checkpoint(path, base.as_ref(), current));
          }
        }
        let version = match staged {
          // Nothing to record, so the mount keeps the version it has.
          None => current.cloned(),
          Some(_) if txn.caps().is_transient() => None,
          Some(staged) => match current {
            Some(current) if Some(current) != staged.base.as_ref() => {
              Some(txn.rebase(staged, current).await?)
            }
            _ => Some(staged.next.clone()),
          },
        };
        mounts.push(MountVersion {
          path: path.clone(),
          version,
          recovery: self.world.vfs.recovery(path),
        });
      }
      self.world.vfs.validate_recovery(&mounts)?;
      let manifest = Manifest {
        format: Manifest::FORMAT,
        generation: previous.map_or(1, |generation| generation + 1),
        mounts,
        outbox: outbox.clone(),
        held: parked.clone(),
        images: images.clone(),
        effects: unrecorded.clone(),
        kernel: kernel.clone(),
        trusted_wasm: self.world.granted_wasm(),
        ..Manifest::default()
      };
      // The log takes in the effects of a draft this generation supersedes,
      // unless it's the one this sandbox took or swapped in.
      let own = self.common().drafted.clone();
      let generation = manifest.generation;
      let committed_mounts = manifest.mounts.clone();
      match self
        .world
        .manifests
        .swap_superseding(previous, manifest, own)
        .await
      {
        Ok(manifest) => {
          // The generation holds the outbox and the effects now, whatever
          // happens to the working trees below: a later commit mustn't take
          // them in again, or they'd be delivered twice.
          self.common().unstage(outbox.len());
          self.recorded(recorded);
          let recovery = self
            .move_onto(&mounted, &staged, manifest.generation, &manifest.mounts)
            .await;
          return self.committed_result(manifest, recovery);
        }
        Err(mut error) if self.is_visible_generation(&error, generation) => {
          self.common().unstage(outbox.len());
          self.recorded(recorded);
          let mut outcome = *error.transaction.take().expect("a linked generation");
          outcome.extend(
            self
              .move_onto(&mounted, &staged, generation, &committed_mounts)
              .await,
          );
          return Err(outcome.into_error(error.errno));
        }
        Err(error) if error.errno == Errno::Estale && error.transaction.is_none() => {}
        Err(error) => return Err(error),
      }
    }
    Err(SysError::new(
      Errno::Estale,
      format!("the manifest kept moving for {COMMIT_ATTEMPTS} attempts"),
    ))
  }

  fn is_visible_generation(&self, error: &SysError, generation: u64) -> bool {
    error.transaction.as_ref().is_some_and(|outcome| {
      outcome.is_visible()
        && outcome.context() == self.world.manifests.context()
        && outcome.generation() == generation
    })
  }

  fn committed_result(
    &self,
    manifest: Manifest,
    recovery: Vec<RecoveryIssue>,
  ) -> SysResult<Manifest> {
    let Some(issue) = recovery.first() else {
      return Ok(manifest);
    };
    let errno = issue.error.errno;
    Err(
      TransactionOutcome::Committed {
        context: self.world.manifests.context(),
        generation: manifest.generation,
        recovery,
      }
      .into_error(errno),
    )
  }

  async fn move_onto(
    &self,
    mounted: &[(String, Arc<dyn Txn>)],
    staged: &[Option<Staged>],
    generation: u64,
    mounts: &[MountVersion],
  ) -> Vec<RecoveryIssue> {
    let mut recovery = Vec::new();
    // The mounts that kept what they staged as their base, which no
    // generation names, so it must stay protected as staged, with the
    // version this generation recorded for them.
    let mut kept = BTreeMap::new();
    for (((path, txn), mount), staged) in mounted.iter().zip(mounts).zip(staged) {
      // A guest can write while the commit runs, so a staged mount adopts
      // its new base instead of replacing its tree with it, which would drop
      // what was written since it staged.
      let adopted = match (&mount.version, staged) {
        (Some(version), Some(staged)) => {
          let adopted = txn.adopt(staged, version).await;
          if *version != staged.next && txn.base().as_ref() == Some(&staged.next) {
            kept.insert(path.clone(), version.clone());
          }
          adopted
        }
        (Some(version), None) => txn.checkout(Some(version)).await,
        (None, Some(staged)) if txn.caps().is_transient() => {
          txn.adopt(staged, &staged.next).await
        }
        _ => Ok(()),
      };
      if let Err(error) = adopted {
        recovery.push(RecoveryIssue {
          action: if staged.is_some() {
            RecoveryAction::AdoptMount { path: path.clone() }
          } else {
            RecoveryAction::CheckoutMount { path: path.clone() }
          },
          error,
        });
      }
    }
    if let Err(error) = self.world.manifests.based_on(generation).await {
      recovery.push(RecoveryIssue {
        action: RecoveryAction::ProtectBase,
        error,
      });
    }
    // Committed, so the base keeps it now. Failing to forget it only keeps
    // it longer. A mount that kept what it staged as its base, or failed to
    // adopt, still needs it, so then it's all kept until the next commit,
    // which stages each mount again.
    if kept.is_empty() && recovery.is_empty() {
      let _ = self.world.manifests.unstaged().await;
    }
    self.common().committed = kept;
    recovery
  }

  /// Makes `manifest`, which the host built, the generation after
  /// `previous`, recording in it the effects no generation has yet.
  pub(super) async fn append_generation(
    &self,
    previous: Option<u64>,
    mut manifest: Manifest,
  ) -> SysResult<Manifest> {
    let _persistence = self.world.persistence.lock().await;
    let (recorded, unrecorded) = self.unrecorded();
    manifest.effects = unrecorded;
    // The trust the host granted carries on, whichever generation the host
    // built this one from.
    manifest.trusted_wasm = self.world.granted_wasm();
    let own = self.common().drafted.clone();
    let generation = manifest.generation;
    let result = self
      .world
      .manifests
      .swap_superseding(previous, manifest, own)
      .await;
    if result.is_ok()
      || result
        .as_ref()
        .is_err_and(|error| self.is_visible_generation(error, generation))
    {
      self.recorded(recorded);
    }
    result
  }

  /// The id of the draft this sandbox last took or swapped in, whose
  /// effects it holds; see [`Manifests::swap_superseding`].
  pub(super) fn own_draft(&self) -> Option<String> {
    self.common().drafted.clone()
  }

  /// The `Immediate` effects no generation has taken in yet, oldest first,
  /// and how far into every record this sandbox has kept they reach. They're
  /// sealed: a repeat of the last one admitted after this gets a record of
  /// its own, so [`recorded`](Self::recorded) lets go of exactly these.
  pub(super) fn unrecorded(&self) -> (usize, Vec<EffectRecord>) {
    let mut common = self.common();
    let end = common.taken + common.effects.len();
    common.sealed = end;
    (end, common.effects())
  }

  /// Notes that a generation took in the effects before `recorded`, and
  /// lets them go.
  fn recorded(&self, recorded: usize) {
    self.common().forget_effects(recorded);
  }

  /// Sends every outbox entry no generation has delivered yet. Refused with
  /// `EACCES` in a contained sandbox: its entries are published by promoting
  /// it, and dropped when it's discarded, so it must not send them itself.
  ///
  /// An entry's key is `context:incarnation:generation:sequence`, which a
  /// retry repeats, and no other machine does: see [`Manifests::incarnation`].
  /// An entry a promotion carried here keeps the key it had in the fork, in
  /// [`OutboxEntry::key`], so a retry after the promotion repeats it too.
  pub(super) async fn deliver(&self) -> SysResult<Vec<Delivery>> {
    if self.world.vfs.contained() {
      return Err(SysError::denied(
        "a contained sandbox can't deliver its outbox: promoting it publishes it, \
         and discarding it drops it",
      ));
    }
    let context = self.world.manifests.context();
    let incarnation = self.world.manifests.incarnation().await?;
    let mut deliveries = Vec::new();
    for (generation, entry) in self.world.manifests.undelivered().await? {
      let key = delivery_key(&context, &incarnation, generation, &entry);
      let result = match self.publish(&entry, &key).await {
        Published::Delivered => {
          self
            .world
            .manifests
            .delivered(generation, entry.sequence)
            .await?;
          Ok(())
        }
        Published::Retry(error) => Err(error),
        Published::Rejected(error) => {
          self
            .world
            .manifests
            .rejected(generation, entry.sequence)
            .await?;
          Err(error)
        }
      };
      deliveries.push(Delivery {
        generation,
        sequence: entry.sequence,
        tool: entry.tool,
        key,
        result,
      });
    }
    Ok(deliveries)
  }

  async fn publish(&self, entry: &OutboxEntry, key: &str) -> Published {
    if entry.tool != FETCH_TOOL {
      let Some(host) = self.world.host.clone() else {
        return Published::Retry(SysError::unsupported(format!(
          "no host can publish {}",
          entry.tool
        )));
      };
      return match host.publish(entry, key).await {
        Ok(()) => Published::Delivered,
        Err(error) => Published::Retry(error),
      };
    }
    match self.send(entry, key).await {
      Ok(response) => classify(response.status),
      Err(error) => Published::Retry(error),
    }
  }

  async fn send(
    &self,
    entry: &OutboxEntry,
    key: &str,
  ) -> SysResult<VmBuffer<FetchResponse>> {
    let network = self
      .world
      .network
      .clone()
      .ok_or_else(|| SysError::unsupported("no network can deliver a staged fetch"))?;
    let decode = |error: serde_json::Error| SysError::invalid(error.to_string());
    let arguments = entry.arguments.to_value().map_err(decode)?;
    let field = |name: &str| arguments.get(name).cloned().unwrap_or(Value::Null);
    let mut headers: Vec<(String, String)> =
      serde_json::from_value(field("headers")).map_err(decode)?;
    headers.push(("idempotency-key".to_owned(), key.to_owned()));
    let request = FetchRequest {
      method: serde_json::from_value(field("method")).map_err(decode)?,
      url: serde_json::from_value(field("url")).map_err(decode)?,
      headers,
      body: body_from_json(field("body")).map_err(decode)?,
    };
    // The host delivers the outbox for itself, not for a process.
    network
      .fetch(VmBuffer::unbudgeted(request), Budget::unlimited())
      .await
  }

  /// Serves `request`, a fetch, for `call`. The request's parts move into
  /// the [`FetchRequest`] the network gets, which keeps the request's
  /// charge, and the response's parts are charged as they arrive, until
  /// the call's reply holds them.
  pub(super) async fn fetch(
    &self,
    request: VmBuffer<Request>,
    call: Option<Slot>,
  ) -> SysResult<Reply> {
    let Request::Fetch {
      body,
      response,
      effect,
      ..
    } = &*request
    else {
      unreachable!("fetch is called for Fetch")
    };
    if matches!(body, Body::Stream) || *response == ResponseMode::Stream {
      return Err(unsupported(&request));
    }
    let effect = *effect;
    let network = self
      .world
      .network
      .clone()
      .ok_or_else(|| unsupported(&request))?;
    // Only its opcode and name are read once its parts have moved.
    let shell = Request::Fetch {
      method: String::new(),
      url: String::new(),
      headers: Vec::new(),
      body: Body::Empty,
      response: ResponseMode::Buffered,
      effect,
    };
    let fetch = request.map(|request| match request {
      Request::Fetch {
        method,
        url,
        headers,
        body,
        ..
      } => FetchRequest {
        method,
        url,
        headers,
        body: match body {
          Body::Bytes(bytes) => bytes,
          Body::Empty | Body::Stream => Vec::new(),
        },
      },
      _ => unreachable!("fetch is called for Fetch"),
    });
    let effect = network.classify(&fetch, effect)?;
    self.admit(&shell, effect)?;
    self.record(&shell, effect)?;
    self.admitted(call, effect);

    if effect == Effect::Staged {
      // The entry's arguments take over the fetch's charge.
      let arguments = fetch.map(|fetch| {
        Json::from_value(&serde_json::json!({
          "method": fetch.method,
          "url": fetch.url,
          "headers": fetch.headers,
          "body": body_to_json(fetch.body),
        }))
      });
      self.stage(FETCH_TOOL, arguments, Json::null(), true)?;
      return Ok(Reply::Response {
        status: 202,
        headers: Vec::new(),
        body: Vec::new(),
      });
    }

    let budget = lock(&self.pending).calls.budget.clone();
    let response = network.fetch(fetch, budget).await?;
    // The response's buffer has held it since it arrived, and the call's
    // reply goes on holding it until the engine takes it.
    if let Some(call) = call {
      lock(&self.pending).calls.arrived(call, response.size());
    }
    // `arrived` has made the call's reply room the response's size, and the
    // reply holds the bytes under it from here; a call the engine waits for
    // hands them straight to the guest.
    let FetchResponse {
      status,
      headers,
      body,
    } = response.uncharged();
    Ok(Reply::Response {
      status,
      headers,
      body,
    })
  }

  /// Refuses an `Immediate` effect in a contained sandbox.
  pub(super) fn admit(&self, request: &Request, effect: Effect) -> SysResult<()> {
    if self.world.vfs.contained() && matches!(effect, Effect::Immediate { .. }) {
      return Err(SysError::denied(format!(
        "{}: a contained sandbox can't take effects that can't be undone",
        request.name()
      )));
    }
    Ok(())
  }

  /// Adds an entry to the outbox, charged to the sandbox's budget. Its
  /// `arguments` bring their charge with them, which moves to the sandbox's
  /// budget if it's elsewhere: with `refuse`, refused with `EAGAIN` if the
  /// budget has no room, for a call not yet made, and otherwise counted
  /// whatever the limit.
  fn stage(
    &self,
    tool: &str,
    arguments: VmBuffer<Json>,
    receipt: Json,
    refuse: bool,
  ) -> SysResult<()> {
    let mut entry = arguments.map(|arguments| OutboxEntry {
      sequence: 0,
      tool: tool.to_owned(),
      arguments,
      receipt,
      key: None,
    });
    if !entry.charged_to(&self.world.budget) {
      if refuse {
        entry.recharge(&self.world.budget).map_err(outbox_full)?;
      } else {
        entry = entry.move_to(&self.world.budget);
      }
    }
    let mut common = self.common();
    let sequence = common.next_sequence()?;
    entry.update(|entry| entry.sequence = sequence);
    common.stage(entry);
    Ok(())
  }

  /// Serves a tool call. Its arguments go to the host still charged, taken
  /// out of the request rather than copied.
  pub(super) async fn call(
    self: &Arc<Self>,
    mut request: VmBuffer<Request>,
    call: Option<Slot>,
  ) -> SysResult<Reply> {
    let Request::Call {
      name,
      arguments,
      effect,
    } = &*request
    else {
      unreachable!("call is called for Call")
    };
    let host = self
      .world
      .host
      .clone()
      .ok_or_else(|| unsupported(&request))?;
    let descriptor = self
      .world
      .tools
      .iter()
      .find(|tool| tool.name == *name)
      .ok_or_else(|| SysError::new(Errno::Enoent, format!("no tool named {name:?}")))?;
    let effect = effect.unwrap_or(descriptor.default_effect);
    if !descriptor.effects.contains(&effect) {
      return Err(SysError::invalid(format!(
        "{name} does not declare the effect {effect:?}"
      )));
    }
    let name = name.clone();
    self.admit(&request, effect)?;
    // A staged call goes in the outbox once the host answers it, so the room
    // for its arguments is taken first: past the limit it doesn't run.
    let room = if effect == Effect::Staged {
      Some(VmBuffer::new(&self.world.budget, arguments.clone()).map_err(outbox_full)?)
    } else {
      None
    };
    self.record(&request, effect)?;
    self.admitted(call, effect);
    let arguments = request.split_off(|request| match request {
      Request::Call { arguments, .. } => std::mem::take(arguments),
      _ => unreachable!("call is called for Call"),
    });
    let caller = crate::host::caller(Process::unowned(Arc::clone(self)));
    let value = host.call(&caller, &name, arguments, effect).await?;
    let value = Json::from_value(&value);
    if let Some(room) = room {
      // The receipt comes from the host, so the entry is counted whatever
      // the limit; the room its arguments took becomes the entry's.
      self.stage(&name, room, value.clone(), false)?;
    }
    Ok(Reply::Json(value))
  }
}

/// What a staged call that doesn't fit gets: the sandbox's budget is full,
/// and a commit, which moves the outbox into a generation, makes room.
fn outbox_full(mut error: SysError) -> SysError {
  error
    .message
    .push_str("; a commit moves the outbox out of memory and makes room");
  error
}

/// A staged fetch's body as it's kept in the outbox: text if it's UTF-8, as
/// a JSON string, and otherwise `{"base64": "..."}`. A JSON array of numbers
/// would take about 32 bytes in memory and 4 in the manifest for each byte.
fn body_to_json(body: Vec<u8>) -> Value {
  match String::from_utf8(body) {
    Ok(text) => Value::String(text),
    Err(error) => serde_json::json!({ "base64": base64::encode(error.as_bytes()) }),
  }
}

/// The body from either form [`body_to_json`] writes, or from the array of
/// numbers that outboxes written before it hold.
fn body_from_json(value: Value) -> Result<Vec<u8>, serde_json::Error> {
  use serde::de::Error;
  match value {
    Value::String(text) => Ok(text.into_bytes()),
    Value::Object(fields) => match fields.get("base64") {
      Some(Value::String(text)) => base64::decode(text)
        .ok_or_else(|| serde_json::Error::custom("the body is not valid base64")),
      _ => Err(serde_json::Error::custom("the body has no base64 text")),
    },
    other => serde_json::from_value(other),
  }
}

#[cfg(test)]
mod tests {
  use super::{body_from_json, body_to_json};
  use serde_json::{Value, json};

  #[test]
  fn text_bodies_are_kept_as_strings() {
    let json = body_to_json(b"{\"a\": 1}".to_vec());
    assert_eq!(json, Value::String("{\"a\": 1}".to_owned()));
    assert_eq!(body_from_json(json).expect("decode"), b"{\"a\": 1}");
  }

  #[test]
  fn other_bodies_are_kept_as_base64() {
    let body = vec![0xff, 0, 0xfe, 1];
    let json = body_to_json(body.clone());
    assert_eq!(json, json!({ "base64": "/wD+AQ==" }));
    assert_eq!(body_from_json(json).expect("decode"), body);
  }

  #[test]
  fn a_body_that_looks_like_the_base64_form_is_still_text() {
    let body = br#"{"base64": "AAAA"}"#.to_vec();
    assert_eq!(
      body_from_json(body_to_json(body.clone())).expect("decode"),
      body
    );
  }

  #[test]
  fn outboxes_from_before_still_decode() {
    let old = json!([104, 105, 255]);
    assert_eq!(body_from_json(old).expect("decode"), [104, 105, 255]);
    assert_eq!(body_from_json(json!([])).expect("decode"), b"");
  }

  #[test]
  fn malformed_bodies_are_refused() {
    assert!(body_from_json(Value::Null).is_err());
    assert!(body_from_json(json!({ "base64": 5 })).is_err());
    assert!(body_from_json(json!({ "base64": "A" })).is_err());
    assert!(body_from_json(json!({})).is_err());
    assert!(body_from_json(json!([256])).is_err());
  }

  /// The size of 1 MiB of body in each form, as JSON text. Run with
  /// `cargo test -p pocket-sandbox --lib -- --ignored --nocapture`.
  #[test]
  #[ignore = "size measurement"]
  fn size_of_a_large_body_in_each_form() {
    let body: Vec<u8> = (0..1_u32 << 20)
      .map(|index| u8::try_from(index * 7 % 256).expect("a byte"))
      .collect();
    let before = serde_json::to_string(&json!(body)).expect("json").len();
    let after = serde_json::to_string(&body_to_json(body))
      .expect("json")
      .len();
    println!("1 MiB body: {before} bytes as an array, {after} as base64");
  }
}
