use super::*;

#[test]
fn utf8_disposition_takes_priority_over_fallback() {
    assert_eq!(
        disposition_filename(
            "attachment; filename=old.txt; filename*=UTF-8''%E4%B8%AD%E6%96%87.txt"
        ),
        Some("中文.txt".into())
    );
    assert_eq!(
        disposition_filename(
            "attachment; filename*=UTF-8'en'%E4%B8%AD%E6%96%87.txt; filename=old.txt"
        ),
        Some("中文.txt".into())
    );
}

#[test]
fn quoted_disposition_preserves_semicolons_and_escaped_quotes() {
    assert_eq!(
        disposition_filename("attachment; filename=\"my; file\\\".txt\"; size=12"),
        Some("my; file\".txt".into())
    );
    assert_eq!(
        disposition_filename("attachment; filename=fallback.txt; filename*=ISO-8859-1''bad%FF.txt"),
        Some("fallback.txt".into())
    );
}

#[test]
fn collision_suffix_keeps_extension() {
    assert_eq!(numbered_filename("report.pdf", 2), "report (2).pdf");
    assert_eq!(numbered_filename("archive.tar.gz", 1), "archive.tar (1).gz");
    assert_eq!(numbered_filename("README", 3), "README (3)");
}

#[test]
fn no_clobber_preserves_existing_file_and_chooses_next_name() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("file.txt"), b"existing").unwrap();
    let temp = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
    std::fs::write(temp.path(), b"new").unwrap();
    let name = persist_file(
        temp,
        directory.path(),
        "file.txt",
        FileConflictPolicy::Rename,
        &CancellationToken::new(),
        &TaskId::new("persist-test"),
        None,
    )
    .unwrap();
    assert_eq!(name, "file (1).txt");
    assert_eq!(
        std::fs::read(directory.path().join("file.txt")).unwrap(),
        b"existing"
    );
    assert_eq!(std::fs::read(directory.path().join(name)).unwrap(), b"new");
}

#[test]
fn fail_on_conflict_cleans_its_own_temporary_file() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("file.txt"), b"existing").unwrap();
    let temp = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
    let temporary_path = temp.path().to_path_buf();
    let result = persist_file(
        temp,
        directory.path(),
        "file.txt",
        FileConflictPolicy::Fail,
        &CancellationToken::new(),
        &TaskId::new("persist-test"),
        None,
    );
    assert!(matches!(
        result,
        Err(DownloadFailure::Error(TaskError {
            code: TaskErrorCode::Storage,
            ..
        }))
    ));
    assert!(!temporary_path.exists());
    assert_eq!(
        std::fs::read(directory.path().join("file.txt")).unwrap(),
        b"existing"
    );
}

#[tokio::test]
async fn checksum_matches_both_algorithms_and_rejects_bad_values() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), b"abc").unwrap();
    let cancel = CancellationToken::new();
    verify_checksum(
        file.path(),
        ChecksumAlgorithm::Md5,
        "900150983CD24FB0D6963F7D28E17F72",
        &cancel,
    )
    .await
    .unwrap();
    verify_checksum(
        file.path(),
        ChecksumAlgorithm::Sha256,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        &cancel,
    )
    .await
    .unwrap();
    assert!(matches!(
        verify_checksum(
            file.path(),
            ChecksumAlgorithm::Md5,
            "00000000000000000000000000000000",
            &cancel
        )
        .await,
        Err(DownloadFailure::Error(TaskError {
            code: TaskErrorCode::Integrity,
            stage: TaskErrorStage::Verifying,
            retryable: false,
            ..
        }))
    ));
}
