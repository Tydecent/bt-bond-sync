mod bluez;
mod bond;
mod cli;
mod files;
mod hive;
mod plan;
mod quick;
mod service;
mod source;
mod transaction;

use std::{
    io::{self, Write},
    process::ExitCode,
};
use thiserror::Error;

#[derive(Clone, Copy, Error, Debug, PartialEq, Eq)]
pub enum SyncError {
    #[error("参数或配置错误：{0}")]
    Usage(&'static str),
    #[error("来源不可用：{0}")]
    Source(&'static str),
    #[error("SYSTEM 损坏、不一致或需要恢复，请完整关闭 Windows 后重新获取一致副本")]
    Hive,
    #[error("拒绝导入：{0}")]
    Reject(&'static str),
    #[error("权限不足，请检查文件读取权限或 root 权限")]
    Permission,
    #[error("事务失败：{0}")]
    Write(&'static str),
    #[error("服务或挂载清理失败：{0}")]
    Service(&'static str),
    #[error("事务仍需恢复，请核对上报的事务及路径，保留备份")]
    Recovery,
}
use SyncError::*;
type Result<T> = std::result::Result<T, SyncError>;
impl SyncError {
    fn code(self) -> u8 {
        match self {
            Usage(_) => 2,
            Source(_) => 3,
            Hive => 4,
            Reject(_) => 5,
            Permission => 6,
            Write(_) => 7,
            Service(_) => 8,
            Recovery => 9,
        }
    }
    fn io(self, err: impl Into<io::Error>) -> Self {
        if err.into().kind() == io::ErrorKind::PermissionDenied {
            Permission
        } else {
            self
        }
    }
}

// A closed reporting pipe must never interrupt a transaction or trigger a retry.
fn report(message: impl std::fmt::Display) {
    let _ = writeln!(io::stdout().lock(), "{message}");
}
fn warn(message: impl std::fmt::Display) {
    let _ = writeln!(io::stderr().lock(), "{message}");
}
// A child inherits other test threads' flock descriptors until exec, even
// with CLOEXEC. Allow concurrent transaction labs, but spawn between labs.
#[cfg(test)]
static TEST_SPAWN: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn main() -> ExitCode {
    std::panic::set_hook(Box::new(|_| warn("内部异常，详细信息已隐藏")));
    match cli::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            warn(err);
            ExitCode::from(err.code())
        }
    }
}
