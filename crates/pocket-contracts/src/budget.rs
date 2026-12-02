//! Byte budgets: how much guest data the host may keep on a guest's behalf.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pocket_abi::SysError;

/// Bytes the host may keep on a guest's behalf. Every buffer the host holds
/// for a guest is a [`Charge`] against one, which gives its bytes back when
/// it's dropped.
///
/// A budget can have a parent ([`child`](Self::child)), and a charge
/// counts against every budget above it as well, so a sandbox can have one
/// budget for all its processes and each process one of its own inside it.
///
/// A charge that would take a budget past its limit is refused with
/// `EAGAIN`, unless the charge is the only thing the budget holds: one
/// buffer larger than the limit can go ahead when nothing else is kept, so
/// the most a budget holds is the larger of its limit and its biggest
/// charge. Cloning a budget shares it.
#[derive(Clone, Default)]
pub struct Budget(Option<Arc<Account>>);

struct Account {
  used: AtomicUsize,
  limit: usize,
  name: &'static str,
  parent: Option<Arc<Account>>,
}

impl Budget {
  /// A budget with no limit, which keeps no count.
  pub fn unlimited() -> Self {
    Self(None)
  }

  /// A budget of `limit` bytes, called `name` in the errors it gives.
  pub fn new(name: &'static str, limit: usize) -> Self {
    Self(Some(Arc::new(Account {
      used: AtomicUsize::new(0),
      limit,
      name,
      parent: None,
    })))
  }

  /// A budget of `limit` bytes inside this one: what's charged to it is
  /// charged to this one too.
  pub fn child(&self, name: &'static str, limit: usize) -> Self {
    Self(Some(Arc::new(Account {
      used: AtomicUsize::new(0),
      limit,
      name,
      parent: self.0.clone(),
    })))
  }

  /// The bytes charged to this budget now, its children's included.
  pub fn used(&self) -> usize {
    self
      .0
      .as_ref()
      .map_or(0, |account| account.used.load(Ordering::Relaxed))
  }

  /// The limit, if there is one.
  pub fn limit(&self) -> Option<usize> {
    self.0.as_ref().map(|account| account.limit)
  }

  /// Whether `charge` is held against this budget itself, rather than
  /// against another, or one inside this one. An unlimited budget holds
  /// nothing.
  pub fn holds(&self, charge: &Charge) -> bool {
    match (&self.0, &charge.account) {
      (Some(budget), Some(account)) => Arc::ptr_eq(budget, account),
      _ => false,
    }
  }

  /// A charge of no bytes, to [grow](Charge::grow) as the buffer does.
  pub fn charge(&self) -> Charge {
    Charge {
      account: self.0.clone(),
      size: 0,
    }
  }

  /// A charge of `size` bytes, or `EAGAIN` if they don't fit.
  pub fn take(&self, size: usize) -> Result<Charge, SysError> {
    let mut charge = self.charge();
    charge.grow(size)?;
    Ok(charge)
  }
}

impl fmt::Debug for Budget {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match &self.0 {
      None => formatter.write_str("Budget(unlimited)"),
      Some(account) => write!(
        formatter,
        "Budget({}: {} of {})",
        account.name,
        account.used.load(Ordering::Relaxed),
        account.limit
      ),
    }
  }
}

/// Bytes held against a [`Budget`], given back when this is dropped.
#[derive(Default)]
pub struct Charge {
  account: Option<Arc<Account>>,
  size: usize,
}

impl Charge {
  /// The bytes this charge holds.
  pub fn size(&self) -> usize {
    self.size
  }

  /// Adds `more` bytes, or refuses with `EAGAIN` and adds nothing if that
  /// would take this charge's budget, or one above it, past its limit while
  /// it holds anything besides this charge.
  pub fn grow(&mut self, more: usize) -> Result<(), SysError> {
    if more == 0 {
      return Ok(());
    }
    let mut level = self.account.as_deref();
    let mut taken = Vec::new();
    while let Some(account) = level {
      if let Err(error) = account.take(more, self.size) {
        for account in taken {
          Account::give(account, more);
        }
        return Err(error);
      }
      taken.push(account);
      level = account.parent.as_deref();
    }
    self.size += more;
    Ok(())
  }

  /// Makes this charge hold `size` bytes, growing it as [`grow`](Self::grow)
  /// does or shrinking it, which never fails.
  pub fn resize(&mut self, size: usize) -> Result<(), SysError> {
    if size > self.size {
      self.grow(size - self.size)
    } else {
      self.shrink(self.size - size);
      Ok(())
    }
  }

  /// Makes this charge hold `size` bytes whatever the limit, for bytes the
  /// host has already: refusing them wouldn't free anything.
  pub fn set(&mut self, size: usize) {
    if size > self.size {
      let more = size - self.size;
      self.walk(|account| {
        account.used.fetch_add(more, Ordering::Relaxed);
      });
    } else {
      self.shrink(self.size - size);
    }
    self.size = size;
  }

  /// A charge of up to `size` of this one's bytes, on the same budget,
  /// taken from this one: the bytes are counted once throughout, so this
  /// can't be refused.
  pub fn split(&mut self, size: usize) -> Charge {
    let size = size.min(self.size);
    self.size -= size;
    Charge {
      account: self.account.clone(),
      size,
    }
  }

  fn shrink(&mut self, less: usize) {
    self.walk(|account| Account::give(account, less));
    self.size -= less;
  }

  fn walk(&self, mut each: impl FnMut(&Account)) {
    let mut level = self.account.as_deref();
    while let Some(account) = level {
      each(account);
      level = account.parent.as_deref();
    }
  }
}

impl Drop for Charge {
  fn drop(&mut self) {
    let size = self.size;
    self.walk(|account| Account::give(account, size));
  }
}

impl fmt::Debug for Charge {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(formatter, "Charge({})", self.size)
  }
}

impl Account {
  /// Adds `more`, unless that passes the limit and something besides the
  /// `own` bytes of the charge asking is held already.
  fn take(&self, more: usize, own: usize) -> Result<(), SysError> {
    let mut used = self.used.load(Ordering::Relaxed);
    loop {
      let others = used.saturating_sub(own);
      if others > 0 && used.saturating_add(more) > self.limit {
        return Err(SysError::again(format!(
          "the {} holds {others} bytes of guest data already, and {more} more \
           would pass its limit of {}: wait for some to be let go",
          self.name, self.limit
        )));
      }
      match self.used.compare_exchange_weak(
        used,
        used.saturating_add(more),
        Ordering::Relaxed,
        Ordering::Relaxed,
      ) {
        Ok(_) => return Ok(()),
        Err(now) => used = now,
      }
    }
  }

  fn give(&self, less: usize) {
    self.used.fetch_sub(less, Ordering::Relaxed);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use pocket_abi::Errno;

  #[test]
  fn a_charge_is_given_back_when_dropped() {
    let budget = Budget::new("process", 10);
    let charge = budget.take(6).unwrap();
    assert_eq!(budget.used(), 6);
    drop(charge);
    assert_eq!(budget.used(), 0);
  }

  #[test]
  fn past_the_limit_is_refused_unless_nothing_else_is_held() {
    let budget = Budget::new("process", 10);
    let mut big = budget.take(25).expect("alone, a charge may pass the limit");
    assert_eq!(
      budget.take(1).unwrap_err().errno,
      Errno::Eagain,
      "nothing more fits beside it"
    );
    big.grow(5).expect("it may keep growing while it's alone");
    let small = budget.charge();
    drop(big);
    let mut small = small;
    small.grow(10).unwrap();
    assert_eq!(budget.take(1).unwrap_err().errno, Errno::Eagain);
  }

  #[test]
  fn a_child_counts_against_its_parent() {
    let sandbox = Budget::new("sandbox", 10);
    let a = sandbox.child("process", 8);
    let b = sandbox.child("process", 8);
    let held = a.take(6).unwrap();
    assert_eq!(sandbox.used(), 6);
    let error = b.take(6).unwrap_err();
    assert_eq!(error.errno, Errno::Eagain);
    assert_eq!(b.used(), 0, "a refused charge takes nothing at any level");
    assert_eq!(sandbox.used(), 6);
    drop(held);
    assert_eq!(sandbox.used(), 0);
  }

  #[test]
  fn set_ignores_the_limit_and_resize_shrinks() {
    let budget = Budget::new("process", 10);
    let _other = budget.take(5).unwrap();
    let mut charge = budget.charge();
    charge.set(20);
    assert_eq!(budget.used(), 25);
    charge.resize(2).unwrap();
    assert_eq!(budget.used(), 7);
    assert!(charge.resize(9).is_err());
    assert_eq!(charge.size(), 2);
  }

  #[test]
  fn a_budget_holds_only_its_own_charges() {
    let sandbox = Budget::new("sandbox", 10);
    let process = sandbox.child("process", 10);
    let charge = process.take(1).unwrap();
    assert!(process.holds(&charge));
    assert!(process.clone().holds(&charge), "a clone is the same budget");
    assert!(!sandbox.holds(&charge));
    assert!(!Budget::new("process", 10).holds(&charge));
    assert!(!Budget::unlimited().holds(&Budget::unlimited().charge()));
  }

  #[test]
  fn an_unlimited_budget_takes_anything() {
    let budget = Budget::unlimited();
    let charge = budget.take(usize::MAX).unwrap();
    assert_eq!(charge.size(), usize::MAX);
    assert_eq!(budget.used(), 0);
  }
}
