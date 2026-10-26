//! 下载文件的归属清单；删除时同时核对路径和文件标识。

use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};

use crate::core::{
    ProtocolSpec, TaskError, TaskErrorCode, TaskErrorStage, TaskId, TaskSnapshot, TaskStatus,
};

const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_FILES: usize = 4096;

pub struct ArtifactStore {
    root: PathBuf,
    lock: Mutex<()>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    task_id: String,
    directories: Vec<PathBuf>,
    owned: Vec<OwnedFile>,
    pending: Option<OwnedFile>,
    /// A legacy completed task cannot establish ownership from its present
    /// filename. Keep this fact across retries rather than adopting the file.
    #[serde(default, skip_serializing_if = "is_false")]
    unverified_legacy_output: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OwnedFile {
    path: PathBuf,
    identity: FileIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "platform", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum FileIdentity {
    Windows {
        volume: u32,
        index: u64,
        creation: u64,
    },
    Unix {
        device: u64,
        inode: u64,
        created_nanos: Option<u128>,
    },
}

impl ArtifactStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            lock: Mutex::new(()),
        }
    }

    pub fn manifest_path(&self, id: &TaskId) -> Result<PathBuf, TaskError> {
        validate_id(id)?;
        Ok(self.root.join(format!("{}.json", id.as_str())))
    }

    pub fn record_temporary(&self, id: &TaskId, path: &Path, file: &File) -> Result<(), TaskError> {
        let _guard = self.lock.lock().map_err(|_| failure("文件记录暂不可用"))?;
        let mut manifest = self.load(id)?.unwrap_or_else(|| empty_manifest(id));
        resolve_pending(&mut manifest)?;
        prune_missing(&mut manifest)?;
        let item = record_from_handle(path, file)?;
        remember_directory(&mut manifest, item.path.parent().unwrap().to_path_buf())?;
        add_owned(&mut manifest, item)?;
        self.save(id, &manifest)
    }

    /// Called only after all writers stop. Never delete an output or a
    /// same-named replacement using a checkpoint path alone.
    pub(crate) fn discard_temporary(&self, id: &TaskId, path: &Path) -> Result<(), TaskError> {
        let _guard = self.lock.lock().map_err(|_| failure("文件记录暂不可用"))?;
        let Some(mut manifest) = self.load(id)? else {
            return Err(failure("缺少临时文件归属记录"));
        };
        if !path
            .file_name()
            .is_some_and(|name| is_temporary_name(name, id))
        {
            return Err(failure("拒绝清理非任务临时文件"));
        }
        let owned = manifest
            .owned
            .iter()
            .find(|item| item.path == path)
            .ok_or_else(|| failure("临时文件不属于当前任务"))?;
        match identity_at(path)? {
            None => {}
            Some(identity) if identity == owned.identity => {
                fs::remove_file(path)
                    .map_err(|_| failure("临时文件清理失败，可通过删除任务及文件重试"))?;
            }
            _ => return Err(failure("临时文件已被替换，拒绝清理")),
        }
        prune_missing(&mut manifest)?;
        self.save(id, &manifest)
    }

    pub(crate) fn verify_temporary(
        &self,
        id: &TaskId,
        path: &Path,
        file: &File,
    ) -> Result<(), TaskError> {
        let _guard = self.lock.lock().map_err(|_| failure("文件记录暂不可用"))?;
        let manifest = self
            .load(id)?
            .ok_or_else(|| failure("缺少临时文件归属记录"))?;
        let identity = file_identity(file)?;
        if !manifest
            .owned
            .iter()
            .any(|item| item.path == path && item.identity == identity)
            || identity_at(path)?.as_ref() != Some(&identity)
        {
            return Err(failure("临时文件归属或实际路径已变化，拒绝恢复"));
        }
        Ok(())
    }

    pub fn prepare_output(&self, id: &TaskId, path: &Path, file: &File) -> Result<(), TaskError> {
        let _guard = self.lock.lock().map_err(|_| failure("文件记录暂不可用"))?;
        let mut manifest = self.load(id)?.unwrap_or_else(|| empty_manifest(id));
        resolve_pending(&mut manifest)?;
        prune_missing(&mut manifest)?;
        let path = canonical_file_path(path)?;
        let identity = file_identity(file)?;
        remember_directory(&mut manifest, path.parent().unwrap().to_path_buf())?;
        manifest.pending = Some(OwnedFile { path, identity });
        self.save(id, &manifest)
    }

    pub fn confirm_output(&self, id: &TaskId, path: &Path) -> Result<(), TaskError> {
        let _guard = self.lock.lock().map_err(|_| failure("文件记录暂不可用"))?;
        let mut manifest = self.load(id)?.ok_or_else(|| failure("下载文件记录缺失"))?;
        let path = canonical_file_path(path)?;
        let pending = manifest.pending.as_ref().filter(|item| item.path == path);
        if let Some(item) = pending {
            if identity_at(&item.path)?.as_ref() != Some(&item.identity) {
                return Err(failure("无法确认下载文件归属"));
            }
            let item = item.clone();
            add_owned(&mut manifest, item)?;
            manifest.pending = None;
            prune_missing(&mut manifest)?;
            return self.save(id, &manifest);
        }
        if let Some(item) = manifest.owned.iter().find(|item| item.path == path) {
            if identity_at(&path)?.as_ref() == Some(&item.identity) {
                return Ok(());
            }
        }
        Err(failure("下载文件记录不匹配"))
    }

    pub fn remember_legacy(&self, task: &TaskSnapshot) -> Result<(), TaskError> {
        let _guard = self.lock.lock().map_err(|_| failure("文件记录暂不可用"))?;
        let manifest = self.with_legacy(task)?;
        self.save(&task.id, &manifest)
    }

    fn discard_output(&self, id: &TaskId, path: &Path) -> Result<(), TaskError> {
        let _guard = self.lock.lock().map_err(|_| failure("文件记录暂不可用"))?;
        let Some(mut manifest) = self.load(id)? else {
            return Ok(());
        };
        let path = canonical_file_path(path)?;
        if manifest
            .pending
            .as_ref()
            .is_some_and(|item| item.path == path)
        {
            manifest.pending = None;
            self.save(id, &manifest)?;
        }
        Ok(())
    }

    pub fn delete_files(&self, task: &TaskSnapshot) -> Result<(), TaskError> {
        if !matches!(&task.spec.protocol, ProtocolSpec::Http { .. }) {
            return Err(failure("暂不支持清理 BT 文件"));
        }
        let _guard = self.lock.lock().map_err(|_| failure("文件记录暂不可用"))?;
        let manifest = self.with_legacy(task)?;
        // 先保存归属，再校验所有候选。部分删除失败后仍能重试。
        self.save(&task.id, &manifest)?;
        if manifest.unverified_legacy_output {
            return Err(failure(
                "旧任务缺少文件归属记录，请取消勾选后删除任务，下载文件需手动处理",
            ));
        }
        let mut candidates = Vec::new();
        for item in &manifest.owned {
            match identity_at(&item.path)? {
                None => {}
                Some(identity) if identity == item.identity => {
                    push_candidate(&mut candidates, item.clone())?
                }
                Some(_) => return Err(failure("下载文件已被替换，请取消勾选后删除任务")),
            }
        }
        // 旧版没有清单的临时文件，仅按任务专属前缀在已知目录内单层查找。
        for directory in &manifest.directories {
            match fs::canonicalize(directory) {
                Ok(current) if current == *directory => {}
                Ok(_) => return Err(failure("下载目录已变化，请取消勾选后删除任务")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(failure("无法确认下载目录")),
            }
            let entries = match fs::read_dir(directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(failure("无法读取下载目录")),
            };
            for entry in entries {
                let entry = entry.map_err(|_| failure("无法读取下载目录"))?;
                if !is_temporary_name(&entry.file_name(), &task.id) {
                    continue;
                }
                let metadata = match fs::symlink_metadata(entry.path()) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => return Err(failure("读取临时文件信息失败")),
                };
                if !metadata.is_file() || metadata.file_type().is_symlink() || is_reparse(&metadata)
                {
                    continue;
                }
                let path = canonical_file_path(&entry.path())?;
                if let Some(identity) = identity_at(&path)? {
                    push_candidate(&mut candidates, OwnedFile { path, identity })?;
                }
            }
        }
        // 校验结束后仍再次核对，避免枚举期间被替换的文件被删除。
        for item in candidates {
            match identity_at(&item.path)? {
                None => continue,
                Some(identity) if identity == item.identity => {}
                Some(_) => return Err(failure("下载文件已变化，请重试")),
            }
            match fs::remove_file(&item.path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(failure("删除下载文件失败，请检查文件是否被占用")),
            }
        }
        Ok(())
    }

    fn with_legacy(&self, task: &TaskSnapshot) -> Result<Manifest, TaskError> {
        let loaded = self.load(&task.id)?;
        let legacy = loaded.is_none();
        let mut manifest = loaded.unwrap_or_else(|| empty_manifest(&task.id));
        if legacy
            && task.status == TaskStatus::Completed
            && matches!(&task.spec.protocol, ProtocolSpec::Http { .. })
        {
            manifest.unverified_legacy_output = true;
        }
        resolve_pending(&mut manifest)?;
        prune_missing(&mut manifest)?;
        let directory = &task.spec.target.directory;
        if !directory.is_absolute() {
            return Err(failure("下载目录不是绝对路径"));
        }
        let directory = match fs::canonicalize(directory) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(manifest),
            Err(_) => return Err(failure("无法确认下载目录")),
        };
        remember_directory(&mut manifest, directory.clone())?;
        Ok(manifest)
    }

    fn load(&self, id: &TaskId) -> Result<Option<Manifest>, TaskError> {
        let path = self.manifest_path(id)?;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(failure("读取下载文件记录失败")),
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| failure("读取下载文件记录失败"))?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(failure("下载文件记录过大"));
        }
        let manifest: Manifest =
            serde_json::from_slice(&bytes).map_err(|_| failure("下载文件记录损坏"))?;
        if manifest.task_id != id.as_str()
            || manifest.owned.len() + usize::from(manifest.pending.is_some()) > MAX_FILES
            || manifest.directories.len() > MAX_FILES
        {
            return Err(failure("下载文件记录不匹配"));
        }
        for item in manifest.owned.iter().chain(manifest.pending.iter()) {
            validate_file_path(&item.path)?;
        }
        if manifest.directories.iter().any(|path| !path.is_absolute()) {
            return Err(failure("下载目录记录无效"));
        }
        Ok(Some(manifest))
    }

    fn save(&self, id: &TaskId, manifest: &Manifest) -> Result<(), TaskError> {
        let path = self.manifest_path(id)?;
        let bytes = serde_json::to_vec(manifest).map_err(|_| failure("保存下载文件记录失败"))?;
        if bytes.len() as u64 > MAX_BYTES
            || manifest.owned.len() + usize::from(manifest.pending.is_some()) > MAX_FILES
        {
            return Err(failure("下载文件记录已达上限"));
        }
        fs::create_dir_all(&self.root).map_err(|_| failure("创建下载文件记录目录失败"))?;
        let mut temporary = tempfile::NamedTempFile::new_in(&self.root)
            .map_err(|_| failure("创建下载文件记录失败"))?;
        temporary
            .write_all(&bytes)
            .and_then(|_| temporary.flush())
            .and_then(|_| temporary.as_file().sync_all())
            .map_err(|_| failure("保存下载文件记录失败"))?;
        temporary
            .persist(path)
            .map_err(|_| failure("提交下载文件记录失败"))?;
        Ok(())
    }
}

impl crate::http::DownloadFileTracker for ArtifactStore {
    fn record_temporary(&self, id: &TaskId, path: &Path, file: &File) -> Result<(), TaskError> {
        ArtifactStore::record_temporary(self, id, path, file)
    }
    fn prepare_output(&self, id: &TaskId, path: &Path, file: &File) -> Result<(), TaskError> {
        ArtifactStore::prepare_output(self, id, path, file)
    }
    fn confirm_output(&self, id: &TaskId, path: &Path) -> Result<(), TaskError> {
        ArtifactStore::confirm_output(self, id, path)
    }
    fn discard_output(&self, id: &TaskId, path: &Path) -> Result<(), TaskError> {
        ArtifactStore::discard_output(self, id, path)
    }
}

fn empty_manifest(id: &TaskId) -> Manifest {
    Manifest {
        task_id: id.as_str().to_owned(),
        ..Manifest::default()
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn validate_id(id: &TaskId) -> Result<(), TaskError> {
    if id.as_str().is_empty()
        || id.as_str().len() > 128
        || !id
            .as_str()
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err(failure("任务标识无效"));
    }
    Ok(())
}

fn valid_name(name: &OsStr) -> bool {
    let path = Path::new(name);
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return false;
    }
    let text = name.to_string_lossy();
    !text.ends_with(['.', ' '])
        && !text
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
}

fn validate_file_path(path: &Path) -> Result<(), TaskError> {
    if !path.is_absolute() || !path.file_name().is_some_and(valid_name) || path.parent().is_none() {
        return Err(failure("下载文件路径无效"));
    }
    Ok(())
}

fn canonical_file_path(path: &Path) -> Result<PathBuf, TaskError> {
    validate_file_path(path)?;
    let parent =
        fs::canonicalize(path.parent().unwrap()).map_err(|_| failure("无法确认下载目录"))?;
    Ok(parent.join(path.file_name().unwrap()))
}

fn record_from_handle(path: &Path, file: &File) -> Result<OwnedFile, TaskError> {
    let path = canonical_file_path(path)?;
    let identity = file_identity(file)?;
    if identity_at(&path)?.as_ref() != Some(&identity) {
        return Err(failure("无法确认临时文件归属"));
    }
    Ok(OwnedFile { path, identity })
}

fn identity_at(path: &Path) -> Result<Option<FileIdentity>, TaskError> {
    validate_file_path(path)?;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(failure("读取下载文件信息失败")),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() || is_reparse(&metadata) {
        return Err(failure("下载路径不是普通文件，请取消勾选后删除任务"));
    }
    if canonical_file_path(path)? != path {
        return Err(failure("下载目录已变化，请取消勾选后删除任务"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .map_err(|_| failure("打开下载文件失败"))?;
    Ok(Some(file_identity(&file)?))
}

#[cfg(windows)]
pub(crate) fn file_identity(file: &File) -> Result<FileIdentity, TaskError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` owns a live handle for this call, and `info` is writable
    // storage for the exact structure expected by the Windows API.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(failure("读取下载文件标识失败"));
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0
        || !file
            .metadata()
            .map_err(|_| failure("读取下载文件信息失败"))?
            .is_file()
    {
        return Err(failure("下载路径不是普通文件"));
    }
    Ok(FileIdentity::Windows {
        volume: info.dwVolumeSerialNumber,
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        creation: (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
            | u64::from(info.ftCreationTime.dwLowDateTime),
    })
}

#[cfg(unix)]
pub(crate) fn file_identity(file: &File) -> Result<FileIdentity, TaskError> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file
        .metadata()
        .map_err(|_| failure("读取下载文件标识失败"))?;
    if !metadata.is_file() {
        return Err(failure("下载路径不是普通文件"));
    }
    Ok(FileIdentity::Unix {
        device: metadata.dev(),
        inode: metadata.ino(),
        created_nanos: metadata
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|time| time.as_nanos()),
    })
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn file_identity(_: &File) -> Result<FileIdentity, TaskError> {
    Err(failure("当前系统不支持确认文件归属"))
}

fn is_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

fn add_owned(manifest: &mut Manifest, item: OwnedFile) -> Result<(), TaskError> {
    if let Some(previous) = manifest
        .owned
        .iter()
        .find(|previous| previous.path == item.path)
    {
        return if previous.identity == item.identity {
            Ok(())
        } else {
            Err(failure("下载文件归属冲突"))
        };
    }
    if manifest.owned.len() >= MAX_FILES {
        return Err(failure("下载文件记录已达上限"));
    }
    manifest.owned.push(item);
    Ok(())
}

fn resolve_pending(manifest: &mut Manifest) -> Result<(), TaskError> {
    if let Some(item) = manifest.pending.as_ref() {
        if pending_identity(&item.path)?.as_ref() == Some(&item.identity) {
            let item = item.clone();
            add_owned(manifest, item)?;
        }
        manifest.pending = None;
    }
    Ok(())
}

// 候选输出可能碰到同名文件、目录或链接；这些都不是本任务的文件。
fn pending_identity(path: &Path) -> Result<Option<FileIdentity>, TaskError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(failure("读取候选下载文件信息失败")),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() || is_reparse(&metadata) {
        return Ok(None);
    }
    if canonical_file_path(path)? != path {
        return Ok(None);
    }
    identity_at(path)
}

fn prune_missing(manifest: &mut Manifest) -> Result<(), TaskError> {
    let mut kept = Vec::new();
    for item in manifest.owned.drain(..) {
        match fs::symlink_metadata(&item.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(failure("读取下载文件信息失败")),
            Ok(_) => kept.push(item),
        }
    }
    manifest.owned = kept;
    Ok(())
}

fn remember_directory(manifest: &mut Manifest, path: PathBuf) -> Result<(), TaskError> {
    if !manifest.directories.contains(&path) {
        if manifest.directories.len() >= MAX_FILES {
            return Err(failure("下载目录记录已达上限"));
        }
        manifest.directories.push(path);
    }
    Ok(())
}

fn push_candidate(candidates: &mut Vec<OwnedFile>, item: OwnedFile) -> Result<(), TaskError> {
    if candidates.iter().any(|previous| previous.path == item.path) {
        return Ok(());
    }
    if candidates.len() >= MAX_FILES {
        return Err(failure("待删除文件数量过多"));
    }
    candidates.push(item);
    Ok(())
}

fn is_temporary_name(name: &OsStr, id: &TaskId) -> bool {
    if id.as_str().len() > 64 {
        return false;
    }
    let Some(name) = name.to_str() else {
        return false;
    };
    let prefix = format!(".bitdloader-{}-", id.as_str());
    name.strip_prefix(&prefix)
        .and_then(|value| value.strip_suffix(".part"))
        .is_some_and(|random| {
            !random.is_empty() && random.bytes().all(|c| c.is_ascii_alphanumeric())
        })
}

fn failure(message: &str) -> TaskError {
    TaskError {
        code: TaskErrorCode::Storage,
        stage: TaskErrorStage::Writing,
        message: message.to_owned(),
        detail: None,
        retryable: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completed_task(directory: &Path) -> TaskSnapshot {
        let spec = serde_json::from_value(serde_json::json!({
            "target": { "directory": directory, "name": "finished.bin" },
            "protocol": { "type": "http", "url": "https://example.com/finished.bin" }
        }))
        .unwrap();
        let mut task = TaskSnapshot::new(TaskId::new("legacy-download"), spec);
        task.status = TaskStatus::Completed;
        task
    }

    #[test]
    fn legacy_completed_task_cannot_adopt_a_present_same_named_file() {
        let directory = tempfile::tempdir().unwrap();
        let task = completed_task(directory.path());
        let path = directory.path().join("finished.bin");
        fs::write(&path, b"a user's replacement file").unwrap();
        let root = directory.path().join("manifests");
        let store = ArtifactStore::new(root.clone());

        // Remembering before a manual retry must not turn the old pathname
        // into an ownership claim, including after the application restarts.
        store.remember_legacy(&task).unwrap();
        let manifest = store.load(&task.id).unwrap().unwrap();
        assert!(manifest.unverified_legacy_output);
        assert!(manifest.owned.is_empty());
        drop(store);
        let reopened = ArtifactStore::new(root);
        let failure = reopened.delete_files(&task).unwrap_err();
        assert!(failure.message.contains("缺少文件归属记录"));
        assert_eq!(fs::read(path).unwrap(), b"a user's replacement file");
    }

    #[test]
    fn completed_output_with_recorded_identity_can_still_be_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let task = completed_task(directory.path());
        let path = directory.path().join("finished.bin");
        let mut file = File::create(&path).unwrap();
        file.write_all(b"owned output").unwrap();
        file.sync_all().unwrap();
        let store = ArtifactStore::new(directory.path().join("manifests"));
        store.prepare_output(&task.id, &path, &file).unwrap();
        drop(file);
        store.confirm_output(&task.id, &path).unwrap();

        store.delete_files(&task).unwrap();

        assert!(!path.exists());
        assert!(
            !store
                .load(&task.id)
                .unwrap()
                .unwrap()
                .unverified_legacy_output
        );
    }
}
