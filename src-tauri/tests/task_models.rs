use bitdloader_lib::core::{
    BtSource, CreateTaskRequest, FileConflictPolicy, HttpOptions, ProtocolSpec, ProtocolStatus,
    ProxyChoice, RateLimit, SeedingStatus, TaskId, TaskPriority, TaskSnapshot, TaskSpec,
    TaskStatus,
};
use serde_json::{json, Value};
use std::path::PathBuf;

fn http_spec() -> Value {
    json!({
        "target": { "directory": "downloads" },
        "protocol": {
            "type": "http",
            "url": "https://example.com/archive.zip"
        }
    })
}

#[test]
fn http_creation_defaults_and_snapshot_round_trip() {
    let request: CreateTaskRequest =
        serde_json::from_value(json!({ "spec": http_spec() })).unwrap();
    assert_eq!(request.spec.options.priority, TaskPriority::Normal);
    assert_eq!(request.spec.options.download_limit, RateLimit::Inherit);
    assert_eq!(request.spec.options.proxy, ProxyChoice::Inherit);
    assert_eq!(
        request.spec.options.file_conflict,
        FileConflictPolicy::Rename
    );

    let task = TaskSnapshot::new(TaskId::new("task-http"), request.spec);
    assert_eq!(task.status, TaskStatus::Queued);
    let value = serde_json::to_value(&task).unwrap();
    assert_eq!(value["id"], "task-http");
    assert_eq!(value["spec"]["protocol"]["type"], "http");
    assert_eq!(
        value["spec"]["options"]["downloadLimit"],
        json!({ "type": "inherit" })
    );
    assert_eq!(value["protocol"]["type"], "http");
    assert_eq!(value["protocol"]["activeConnections"], 0);
    assert!(value["protocol"]["rangeSupported"].is_null());
    assert!(value["progress"]["totalBytes"].is_null());
    assert!(value["progress"]["etaSeconds"].is_null());
    assert_eq!(serde_json::from_value::<TaskSnapshot>(value).unwrap(), task);
}

#[test]
fn bt_options_and_seeding_remain_separate_from_download_completion() {
    let spec: TaskSpec = serde_json::from_value(json!({
        "target": { "directory": "downloads" },
        "options": { "startPaused": true },
        "protocol": {
            "type": "bt",
            "source": {
                "type": "magnet",
                "uri": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
            },
            "options": {
                "selectedFiles": [0, 2],
                "sequential": true,
                "uploadLimit": { "type": "bytes_per_second", "value": 1024 },
                "seedPolicy": "until_stopped"
            }
        }
    }))
    .unwrap();

    let mut task = TaskSnapshot::new(TaskId::new("task-bt"), spec);
    assert_eq!(task.status, TaskStatus::Paused);
    assert_eq!(
        task.protocol,
        ProtocolStatus::Bt {
            metadata_ready: false,
            connected_peers: 0,
            seeding: SeedingStatus::Inactive,
        }
    );
    if let ProtocolSpec::Bt { options, .. } = &task.spec.protocol {
        assert_eq!(options.selected_files, Some(vec![0, 2]));
    } else {
        panic!("Expected a BT specification");
    }

    // Download completion does not imply that BT uploads have stopped.
    task.status = TaskStatus::Completed;
    task.progress.total_bytes = Some(4096);
    task.progress.completed_bytes = 4096;
    task.protocol = ProtocolStatus::Bt {
        metadata_ready: true,
        connected_peers: 4,
        seeding: SeedingStatus::Seeding,
    };
    let value = serde_json::to_value(&task).unwrap();
    assert_eq!(value["status"], "completed");
    assert_eq!(value["protocol"]["seeding"], "seeding");
    assert_eq!(serde_json::from_value::<TaskSnapshot>(value).unwrap(), task);
}

#[test]
fn torrent_file_source_round_trips_without_reading_the_file() {
    let spec: TaskSpec = serde_json::from_value(json!({
        "target": { "directory": "downloads", "name": "chosen-name" },
        "protocol": {
            "type": "bt",
            "source": { "type": "torrent_file", "path": "fixtures/example.torrent" }
        }
    }))
    .unwrap();
    if let ProtocolSpec::Bt { source, .. } = &spec.protocol {
        assert_eq!(
            source,
            &BtSource::TorrentFile {
                path: PathBuf::from("fixtures/example.torrent"),
            }
        );
    } else {
        panic!("Expected a BT specification");
    }
    assert_eq!(
        serde_json::from_value::<TaskSpec>(serde_json::to_value(&spec).unwrap()).unwrap(),
        spec
    );
}

#[test]
fn protocol_specific_options_cannot_be_mixed() {
    let mut http = http_spec();
    http["protocol"]["options"] = json!({ "selectedFiles": [0] });
    assert!(serde_json::from_value::<TaskSpec>(http).is_err());

    let bt = json!({
        "target": { "directory": "downloads" },
        "protocol": {
            "type": "bt",
            "source": { "type": "torrent_file", "path": "example.torrent" },
            "options": { "maxConnections": 8 }
        }
    });
    assert!(serde_json::from_value::<TaskSpec>(bt).is_err());

    let mut http_with_bt_source = http_spec();
    http_with_bt_source["protocol"]["source"] = json!({
        "type": "torrent_file", "path": "example.torrent"
    });
    assert!(serde_json::from_value::<TaskSpec>(http_with_bt_source).is_err());
}

#[test]
fn zero_limits_and_connection_counts_are_rejected() {
    for value in [0, -1] {
        assert!(serde_json::from_value::<RateLimit>(json!({
            "type": "bytes_per_second", "value": value
        }))
        .is_err());
    }
    assert!(serde_json::from_value::<RateLimit>(json!({
        "type": "bytes_per_second", "value": 1
    }))
    .is_ok());
    assert_eq!(
        serde_json::from_value::<RateLimit>(json!({ "type": "unlimited" })).unwrap(),
        RateLimit::Unlimited
    );

    for value in [0, 65536] {
        assert!(serde_json::from_value::<HttpOptions>(json!({ "maxConnections": value })).is_err());
    }
    let options: HttpOptions = serde_json::from_value(json!({
        "maxConnections": 1, "maxRetries": 0
    }))
    .unwrap();
    assert_eq!(options.max_connections.unwrap().get(), 1);
    assert_eq!(options.max_retries, Some(0));
}

#[test]
fn creation_request_rejects_backend_owned_state() {
    for (field, value) in [("id", json!("client-id")), ("status", json!("completed"))] {
        let mut request = json!({ "spec": http_spec() });
        request[field] = value;
        assert!(serde_json::from_value::<CreateTaskRequest>(request).is_err());
    }
}
