use std::future::{Future, IntoFuture, Ready, ready};

use futures_util::future::{BoxFuture, Either};
use pocket_abi::{SysError, SysResult, block_on};

/// The result of a file system operation: either already done, or a future
/// that does nothing until it's awaited. Either way it may hold an error, so
/// dropping one unread is a warning:
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// fn sync() {
///   pocket_contracts::Op::ok(());
/// }
/// ```
#[must_use = "an Op may hold an error, and a later one does nothing until it's awaited"]
pub enum Op<T> {
  Ready(SysResult<T>),
  Later(BoxFuture<'static, SysResult<T>>),
}

impl<T> std::fmt::Debug for Op<T> {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Ready(_) => formatter.write_str("Op::Ready"),
      Self::Later(_) => formatter.write_str("Op::Later"),
    }
  }
}

impl<T> Op<T> {
  pub fn ok(value: T) -> Self {
    Self::Ready(Ok(value))
  }

  pub fn err(error: SysError) -> Self {
    Self::Ready(Err(error))
  }

  pub fn later(future: impl Future<Output = SysResult<T>> + Send + 'static) -> Self {
    Self::Later(Box::pin(future))
  }
}

impl<T: Send + 'static> Op<T> {
  pub fn then<U: Send + 'static>(
    self,
    next: impl FnOnce(SysResult<T>) -> SysResult<U> + Send + 'static,
  ) -> Op<U> {
    match self {
      Self::Ready(result) => Op::Ready(next(result)),
      Self::Later(future) => Op::later(async move { next(future.await) }),
    }
  }

  pub fn map<U: Send + 'static>(
    self,
    next: impl FnOnce(T) -> SysResult<U> + Send + 'static,
  ) -> Op<U> {
    self.then(|result| result.and_then(next))
  }

  /// Blocks this thread until the operation is done.
  pub fn wait(self) -> SysResult<T> {
    block_on(self.into_future())
  }

  pub fn and_then<U: Send + 'static>(
    self,
    next: impl FnOnce(T) -> Op<U> + Send + 'static,
  ) -> Op<U> {
    match self {
      Self::Ready(Ok(value)) => next(value),
      Self::Ready(Err(error)) => Op::err(error),
      Self::Later(future) => Op::later(async move { next(future.await?).await }),
    }
  }
}

impl<T> From<SysResult<T>> for Op<T> {
  fn from(result: SysResult<T>) -> Self {
    Self::Ready(result)
  }
}

impl<T: Send + 'static> IntoFuture for Op<T> {
  type Output = SysResult<T>;
  type IntoFuture = Either<Ready<SysResult<T>>, BoxFuture<'static, SysResult<T>>>;

  fn into_future(self) -> Self::IntoFuture {
    match self {
      Self::Ready(result) => Either::Left(ready(result)),
      Self::Later(future) => Either::Right(future),
    }
  }
}
