use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
};

use crate::agent_config::{ConfigResult, check_writable, publish_config};

pub fn regular(path: &Path) -> ConfigResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err("客户端配置必须是普通文件，不能是符号链接"),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("无法检查客户端文件"),
    }
}

pub fn lock(path: &Path, create: bool) -> ConfigResult<File> {
    if !regular(path)? && !create {
        return Err("找不到客户端会话协调锁，未修改历史");
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(path)
        .map_err(|_| "无法打开客户端目录锁")?;
    lock.try_lock()
        .map_err(|_| "客户端目录正被使用，请退出客户端后重试")?;
    Ok(lock)
}

pub fn read(home: &Path, name: &str) -> ConfigResult<Option<Vec<u8>>> {
    let path = home.join(name);
    if !regular(&path)? {
        return Ok(None);
    }
    fs::read(path).map(Some).map_err(|_| "无法读取客户端文件")
}

pub fn replace(home: &Path, name: &str, before: Option<&[u8]>, bytes: &[u8]) -> ConfigResult<()> {
    let dest = home.join(name);
    let mut staging =
        tempfile::NamedTempFile::new_in(home).map_err(|_| "无法创建客户端临时配置")?;
    staging
        .write_all(bytes)
        .and_then(|_| staging.as_file().sync_all())
        .map_err(|_| "无法同步客户端临时配置")?;
    check_writable(&dest).map_err(|_| "客户端配置不可写")?;
    if read(home, name)?.as_deref() != before {
        return Err("客户端配置已被外部修改，未覆盖；请核对当前设置");
    }
    match publish_config(staging, &dest) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err("无法确认客户端配置已落盘，操作记录保留"),
        Err(_) => Err("无法替换客户端配置，操作记录保留"),
    }
}

pub fn remove(home: &Path, name: &str, before: Option<&[u8]>) -> ConfigResult<()> {
    if read(home, name)?.as_deref() != before {
        return Err("客户端配置已被外部修改，未覆盖；请核对当前设置");
    }
    if before.is_some() {
        fs::remove_file(home.join(name)).map_err(|_| "无法移除客户端操作文件")?;
        #[cfg(unix)]
        File::open(home)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| "无法确认客户端文件已移除")?;
    }
    Ok(())
}
