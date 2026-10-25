//! Scheduling contracts without starting HTTP workers. The test controls slot
//! admission with claim_ready, the same operation used by dispatch in production.
use super::*;
use tempfile::TempDir;

fn fixture() -> (TempDir, Arc<TaskManager>) {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(TaskStore::new(directory.path().join("state")).unwrap());
    let manager = Arc::new(TaskManager::new(store, Arc::new(|_| {})).unwrap());
    manager.dispatch_holds.store(1, Ordering::SeqCst);
    (directory, manager)
}

fn spec(directory: &TempDir) -> TaskSpec {
    serde_json::from_value(serde_json::json!({
        "target": { "directory": directory.path() },
        "protocol": { "type": "http", "url": "http://127.0.0.1:9/queue-fixture" },
        "options": { "proxy": { "type": "direct" } }
    }))
    .unwrap()
}

fn enqueue(directory: &TempDir, manager: &Arc<TaskManager>) -> TaskSnapshot {
    manager
        .create(CreateTaskRequest {
            spec: spec(directory),
        })
        .unwrap()
}

fn claim(manager: &Arc<TaskManager>) -> Vec<ReadyTask> {
    manager.dispatch_holds.store(0, Ordering::SeqCst);
    let ready = manager.claim_ready();
    manager.dispatch_holds.store(1, Ordering::SeqCst);
    ready
}

fn ids(tasks: &[TaskSnapshot]) -> Vec<&str> {
    tasks.iter().map(|task| task.id.as_str()).collect()
}

#[test]
fn priority_moves_only_waiting_tasks_without_preempting_workers() {
    let (directory, manager) = fixture();
    let tasks: Vec<_> = (0..6).map(|_| enqueue(&directory, &manager)).collect();
    let workers = claim(&manager);
    assert_eq!(
        workers
            .iter()
            .map(|item| item.0.id.as_str())
            .collect::<Vec<_>>(),
        ids(&tasks[..3])
    );
    manager.prioritize(tasks[5].id.as_str()).unwrap();
    manager.prioritize(tasks[4].id.as_str()).unwrap();
    let queue = manager.queue().unwrap();
    assert_eq!(
        ids(&queue.waiting),
        vec![
            tasks[4].id.as_str(),
            tasks[5].id.as_str(),
            tasks[3].id.as_str()
        ]
    );
    assert_eq!(queue.running.len(), 3);
    assert!(workers.iter().all(|(_, token, _)| !token.is_cancelled()));
    assert!(manager.prioritize(tasks[0].id.as_str()).is_err());
    assert!(claim(&manager).is_empty());
}

#[test]
fn live_limit_reductions_keep_workers_and_wait_for_capacity() {
    let (directory, manager) = fixture();
    let tasks: Vec<_> = (0..5).map(|_| enqueue(&directory, &manager)).collect();
    let proxy: GlobalProxySettings =
        serde_json::from_value(serde_json::json!({ "mode": "direct", "address": "" })).unwrap();
    manager.store.set_proxy_settings(proxy.clone()).unwrap();
    manager
        .set_queue_settings(QueueSettings {
            max_concurrent_downloads: 1,
        })
        .unwrap();
    let first = claim(&manager);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].0.id, tasks[0].id);
    assert!(claim(&manager).is_empty());
    manager
        .set_queue_settings(QueueSettings {
            max_concurrent_downloads: 3,
        })
        .unwrap();
    let extra = claim(&manager);
    assert_eq!(extra.len(), 2);
    manager
        .set_queue_settings(QueueSettings {
            max_concurrent_downloads: 1,
        })
        .unwrap();
    assert_eq!(manager.queue().unwrap().running.len(), 3);
    assert!(claim(&manager).is_empty());
    manager.finish(&first[0].0.id, &first[0].2, Err(DownloadFailure::Cancelled));
    assert!(claim(&manager).is_empty());
    manager.finish(&extra[0].0.id, &extra[0].2, Err(DownloadFailure::Cancelled));
    assert!(claim(&manager).is_empty());
    manager.finish(&extra[1].0.id, &extra[1].2, Err(DownloadFailure::Cancelled));
    assert_eq!(claim(&manager)[0].0.id, tasks[3].id);
    assert_eq!(manager.store.proxy_settings().unwrap(), proxy);
    assert_eq!(
        manager.store.download_directory().unwrap().unwrap(),
        directory.path()
    );
    assert_eq!(
        TaskManager::new(manager.store.clone(), Arc::new(|_| {}))
            .unwrap()
            .queue()
            .unwrap()
            .max_concurrent_downloads,
        1
    );
    for limit in [0, 11] {
        assert!(manager
            .set_queue_settings(QueueSettings {
                max_concurrent_downloads: limit
            })
            .is_err());
    }
    assert_eq!(
        manager
            .store
            .queue_settings()
            .unwrap()
            .max_concurrent_downloads,
        1
    );
    manager
        .set_queue_settings(QueueSettings {
            max_concurrent_downloads: 10,
        })
        .unwrap();
    assert_eq!(claim(&manager).len(), 1);
}

#[test]
fn pause_all_stops_waiting_tasks_without_launching_replacements() {
    let (directory, manager) = fixture();
    let tasks: Vec<_> = (0..6).map(|_| enqueue(&directory, &manager)).collect();
    let workers = claim(&manager);
    let result = manager.pause_all().unwrap();
    assert_eq!(result.changed, 6);
    assert_eq!(result.failed, 0);
    let queue = manager.queue().unwrap();
    assert!(queue.waiting.is_empty());
    assert_eq!(queue.running.len(), 3);
    assert!(queue
        .running
        .iter()
        .all(|task| task.status == TaskStatus::Pausing));
    assert!(workers.iter().all(|(_, token, _)| token.is_cancelled()));
    for task in &tasks[3..] {
        assert_eq!(
            manager.snapshot(task.id.as_str()).unwrap().status,
            TaskStatus::Paused
        );
    }
    for (task, _, diagnostics) in workers {
        manager.finish(&task.id, &diagnostics, Err(DownloadFailure::Cancelled));
    }
    assert!(claim(&manager).is_empty());
    assert!(manager.queue().unwrap().running.is_empty());
    assert!(tasks
        .iter()
        .all(|task| manager.snapshot(task.id.as_str()).unwrap().status == TaskStatus::Paused));
}

#[test]
fn resume_all_scans_history_and_orders_by_creation_without_restarting_finished_tasks() {
    let (directory, manager) = fixture();
    manager
        .set_queue_settings(QueueSettings {
            max_concurrent_downloads: 1,
        })
        .unwrap();
    let running = enqueue(&directory, &manager);
    let workers = claim(&manager);
    let waiting = enqueue(&directory, &manager);
    manager.prioritize(waiting.id.as_str()).unwrap();
    for created in (1..=35).rev() {
        let mut options = spec(&directory);
        options.options.start_paused = true;
        let mut task = TaskSnapshot::new(TaskId::new(format!("paused-{created:02}")), options);
        task.created_at_ms = created;
        manager.store.save_task(&task).unwrap();
    }
    for (name, status) in [
        ("completed", TaskStatus::Completed),
        ("cancelled", TaskStatus::Cancelled),
        ("unrecoverable", TaskStatus::Failed),
    ] {
        let mut task = TaskSnapshot::new(TaskId::new(name), spec(&directory));
        task.status = status;
        task.progress.completed_bytes = 7;
        manager.store.save_task(&task).unwrap();
    }
    let result = manager.resume_all().unwrap();
    assert_eq!(result.changed, 35);
    assert_eq!(result.skipped, 1);
    assert_eq!(result.failed, 0);
    let queue = manager.queue().unwrap();
    assert_eq!(queue.running[0].id, running.id);
    assert!(!workers[0].1.is_cancelled());
    assert_eq!(queue.waiting.len(), 36);
    for (index, task) in queue.waiting[..35].iter().enumerate() {
        assert_eq!(task.id.0, format!("paused-{:02}", index + 1));
        assert!(!task.spec.options.start_paused);
    }
    assert_eq!(queue.waiting[35].id, waiting.id);
    assert_eq!(manager.resume_all().unwrap().changed, 0);
    assert_eq!(manager.queue().unwrap().waiting.len(), 36);
    assert_eq!(
        manager.snapshot("completed").unwrap().status,
        TaskStatus::Completed
    );
    assert_eq!(
        manager.snapshot("cancelled").unwrap().status,
        TaskStatus::Cancelled
    );
}

#[test]
fn stale_queued_stop_cannot_remove_a_newer_run() {
    let (directory, manager) = fixture();
    let task = enqueue(&directory, &manager);
    let old_diagnostics = manager
        .active
        .lock()
        .unwrap()
        .get(task.id.as_str())
        .unwrap()
        .diagnostics
        .clone();
    manager.pause(task.id.as_str()).unwrap();
    manager.resume(task.id.as_str()).unwrap();
    manager.finish(&task.id, &old_diagnostics, Err(DownloadFailure::Cancelled));
    assert_eq!(
        manager.snapshot(task.id.as_str()).unwrap().status,
        TaskStatus::Queued
    );
    assert_eq!(manager.queue().unwrap().waiting.len(), 1);
}

#[test]
fn pause_all_freezes_admission_even_when_slots_are_available() {
    let (directory, manager) = fixture();
    let tasks: Vec<_> = (0..6).map(|_| enqueue(&directory, &manager)).collect();
    manager.dispatch_holds.store(0, Ordering::SeqCst);
    // There are free slots, but pausing the first queued task must not launch
    // replacements before the rest of this batch is stopped.
    let result = manager.pause_all().unwrap();
    assert_eq!(result.changed, 6);
    assert_eq!(result.failed, 0);
    let queue = manager.queue().unwrap();
    assert!(queue.running.is_empty());
    assert!(queue.waiting.is_empty());
    assert!(tasks
        .iter()
        .all(|task| manager.snapshot(task.id.as_str()).unwrap().status == TaskStatus::Paused));
}

#[test]
fn exporting_task_blocks_its_mutations_but_does_not_block_other_tasks() {
    let (directory, manager) = fixture();
    let task = enqueue(&directory, &manager);
    let paused = manager.pause(task.id.as_str()).unwrap();
    manager.exports.lock().unwrap().insert(task.id.0.clone());
    assert!(manager.resume(task.id.as_str()).is_err());
    assert!(manager.retry(task.id.as_str()).is_err());
    assert!(manager.cancel(task.id.as_str()).is_err());
    assert!(manager.delete_with_files(task.id.as_str(), true).is_err());
    assert!(manager
        .update_options(task.id.as_str(), paused.spec, paused.revision)
        .is_err());
    let other = enqueue(&directory, &manager);
    assert_eq!(manager.queue().unwrap().waiting[0].id, other.id);
    assert_eq!(
        manager.snapshot(task.id.as_str()).unwrap().status,
        TaskStatus::Paused
    );
    manager.exports.lock().unwrap().remove(task.id.as_str());
    manager.resume(task.id.as_str()).unwrap();
}
