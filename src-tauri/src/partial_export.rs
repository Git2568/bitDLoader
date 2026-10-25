//! Explicit, no-clobber copies of durable prefixes. Never commits a download.
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tempfile::Builder;

use crate::{
    core::*,
    http::resume::{self, Checkpoint},
    input::sanitize_filename,
    storage::TaskStore,
};

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialExport {
    pub path: PathBuf,
    pub exported_bytes: u64,
    pub total_bytes: Option<u64>,
}

pub(crate) fn export_error(message: impl Into<String>) -> TaskError {
    TaskError {
        code: TaskErrorCode::Storage,
        stage: TaskErrorStage::Writing,
        message: message.into(),
        detail: None,
        retryable: false,
    }
}

pub fn suggested_name(task: &TaskSnapshot) -> String {
    let original = task.spec.target.name.as_deref().unwrap_or("download.bin");
    sanitize_filename(&format!("未完成-{original}"))
}

pub(crate) fn export_prefix(
    checkpoint: &Checkpoint,
    task: &TaskSnapshot,
    store: &TaskStore,
    destination: &Path,
) -> Result<PartialExport, TaskError> {
    if checkpoint.task_id != task.id || checkpoint.durable_bytes == 0 {
        return Err(export_error("当前任务没有可导出的可靠数据"));
    }
    if !destination.is_absolute() || destination.file_name().is_none() {
        return Err(export_error("请选择有效的本地导出文件路径"));
    }
    let parent = destination
        .parent()
        .and_then(|path| fs::canonicalize(path).ok())
        .ok_or_else(|| export_error("导出目录不存在或无法访问"))?;
    let destination = parent.join(destination.file_name().unwrap());
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Err(export_error("导出位置已有同名文件，请选择新的文件名")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(export_error(format!("无法访问导出位置：{error}"))),
    }
    let mut source = resume::open_export_source(checkpoint, &task.spec, store)?;
    let mut output = Builder::new()
        .prefix(".bitdloader-export-")
        .suffix(".tmp")
        .tempfile_in(&parent)
        .map_err(|error| export_error(format!("无法创建导出文件：{error}")))?;
    let mut remaining = checkpoint.durable_bytes;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 256 * 1024];
    while remaining > 0 {
        let wanted = remaining.min(buffer.len() as u64) as usize;
        let count = source
            .read(&mut buffer[..wanted])
            .map_err(|error| export_error(format!("读取已下载数据失败：{error}")))?;
        if count == 0 {
            return Err(export_error("临时文件短于可靠断点，已停止导出"));
        }
        hasher.update(&buffer[..count]);
        output
            .write_all(&buffer[..count])
            .map_err(|error| export_error(format!("写入导出文件失败：{error}")))?;
        remaining -= count as u64;
    }
    if format!("{:x}", hasher.finalize()) != checkpoint.prefix_sha256 {
        return Err(export_error(
            "已下载的数据发生变化，已停止导出，未提交目标文件",
        ));
    }
    store
        .artifacts()
        .verify_temporary(&task.id, &checkpoint.part_path, &source)?;
    output
        .flush()
        .and_then(|()| output.as_file().sync_all())
        .map_err(|error| export_error(format!("同步导出文件失败：{error}")))?;
    output.persist_noclobber(&destination).map_err(|error| {
        export_error(format!(
            "无法保存导出文件，已有文件不会覆盖：{}",
            error.error
        ))
    })?;
    Ok(PartialExport {
        path: destination,
        exported_bytes: checkpoint.durable_bytes,
        total_bytes: checkpoint.total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{artifacts::file_identity, task_manager::TaskManager};
    use std::sync::Arc;

    fn fixture() -> (tempfile::TempDir, Arc<TaskManager>, Checkpoint, Vec<u8>) {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(TaskStore::new(directory.path().join("state")).unwrap());
        let spec: TaskSpec = serde_json::from_value(serde_json::json!({
            "target": { "directory": directory.path(), "name": "movie.mp4" },
            "options": { "startPaused": true },
            "protocol": { "type": "http", "url": "https://example.invalid/movie.mp4" }
        }))
        .unwrap();
        let mut task = TaskSnapshot::new(TaskId::new("export-test"), spec);
        let prefix = b"durable downloaded prefix";
        let whole = [prefix.as_slice(), b"uncommitted tail"].concat();
        let mut temp = Builder::new()
            .prefix(".bitdloader-export-test-")
            .suffix(".part")
            .tempfile_in(directory.path())
            .unwrap();
        temp.write_all(&whole).unwrap();
        temp.as_file().sync_all().unwrap();
        store
            .artifacts()
            .record_temporary(&task.id, temp.path(), temp.as_file())
            .unwrap();
        let checkpoint = Checkpoint {
            version: 1,
            task_id: task.id.clone(),
            generation: "export-generation".into(),
            sequence: 1,
            part_path: fs::canonicalize(temp.path()).unwrap(),
            identity: file_identity(temp.as_file()).unwrap(),
            request_fingerprint: resume::fingerprint(&task.spec),
            final_url_fingerprint: "unused".into(),
            file_name: "movie.mp4".into(),
            etag: None,
            total_bytes: Some(100),
            durable_bytes: prefix.len() as u64,
            prefix_sha256: format!("{:x}", Sha256::digest(prefix)),
            data_complete: false,
            output_path: None,
        };
        let (file, _) = temp.keep().unwrap();
        drop(file);
        task.progress.completed_bytes = checkpoint.durable_bytes;
        task.progress.total_bytes = checkpoint.total_bytes;
        task.resume = Some(checkpoint.info(&task.spec));
        store.save_task(&task).unwrap();
        store.save_resume(&checkpoint).unwrap();
        let manager = Arc::new(TaskManager::new(store, Arc::new(|_| {})).unwrap());
        (directory, manager, checkpoint, whole)
    }

    #[test]
    fn export_copies_only_durable_bytes_and_preserves_task_and_checkpoint() {
        let (directory, manager, checkpoint, original) = fixture();
        let destination = directory.path().join("unfinished.mp4");
        let before = manager.snapshot("export-test").unwrap();
        // No strong ETag is needed to explicitly export local data.
        assert!(!before.resume.as_ref().unwrap().can_resume);
        let exported = manager
            .export_incomplete("export-test", &destination)
            .unwrap();
        assert_eq!(exported.exported_bytes, checkpoint.durable_bytes);
        assert_eq!(
            fs::read(&destination).unwrap(),
            original[..checkpoint.durable_bytes as usize]
        );
        assert_eq!(fs::read(&checkpoint.part_path).unwrap(), original);
        assert_eq!(manager.snapshot("export-test").unwrap(), before);
        let saved = manager
            .store()
            .load_resume(&checkpoint.task_id)
            .unwrap()
            .unwrap();
        assert_eq!(saved.sequence, checkpoint.sequence);
        assert_eq!(saved.prefix_sha256, checkpoint.prefix_sha256);
        // The task lease is released after a successful export.
        manager
            .export_incomplete("export-test", &directory.path().join("second.mp4"))
            .unwrap();
    }

    #[test]
    fn existing_destination_is_never_overwritten() {
        let (directory, manager, checkpoint, original) = fixture();
        let destination = directory.path().join("existing.mp4");
        fs::write(&destination, b"unrelated file").unwrap();
        assert!(manager
            .export_incomplete("export-test", &destination)
            .is_err());
        assert_eq!(fs::read(destination).unwrap(), b"unrelated file");
        assert_eq!(fs::read(checkpoint.part_path).unwrap(), original);
        // The task lease is also released on a failed export.
        manager
            .export_incomplete("export-test", &directory.path().join("another.mp4"))
            .unwrap();
    }

    #[test]
    fn changed_or_truncated_prefix_never_commits_an_export() {
        let (directory, manager, checkpoint, _) = fixture();
        let destination = directory.path().join("damaged.mp4");
        {
            let mut source = fs::OpenOptions::new()
                .write(true)
                .open(&checkpoint.part_path)
                .unwrap();
            source.write_all(b"changed").unwrap();
            source.sync_all().unwrap();
        }
        assert!(manager
            .export_incomplete("export-test", &destination)
            .is_err());
        assert!(!destination.exists());
        assert!(manager
            .store()
            .load_resume(&checkpoint.task_id)
            .unwrap()
            .is_some());
        fs::OpenOptions::new()
            .write(true)
            .open(&checkpoint.part_path)
            .unwrap()
            .set_len(2)
            .unwrap();
        assert!(manager
            .export_incomplete("export-test", &destination)
            .is_err());
        assert!(!destination.exists());
        assert!(!fs::read_dir(directory.path()).unwrap().any(|entry| {
            let entry = entry.unwrap();
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".bitdloader-export-")
                && entry.path().extension().is_some_and(|ext| ext == "tmp")
        }));
    }
}
