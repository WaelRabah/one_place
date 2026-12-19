//! Contract tests for the control channel: what the supervisor promises
//! and what a well-behaved plugin must do.

use std::time::Duration;

use one_place_sdk::auth::PluginContext;
use one_place_sdk::item::{EventKind, Item, ItemKey};
use one_place_sdk::{new_snapshot_id, ControlMsg, Cursor, PluginOutput, SourcePlugin, SyncBatch};

/// A minimal but protocol-correct plugin used to pin the contract.
struct EchoPlugin;

#[async_trait::async_trait]
impl SourcePlugin for EchoPlugin {
    fn manifest(&self) -> one_place_sdk::Manifest {
        one_place_sdk::Manifest {
            id: "echo",
            name: "Echo",
        }
    }

    async fn run(
        &self,
        ctx: PluginContext,
        control: one_place_sdk::Control,
        out: tokio::sync::mpsc::Sender<PluginOutput>,
    ) -> Result<(), one_place_sdk::PluginError> {
        let mut control = control;
        let mut refreshed = 0u32;
        while let Some(msg) = control.recv().await {
            match msg {
                ControlMsg::Refresh => {
                    refreshed += 1;
                    if refreshed == 1 {
                        // First refresh: do a paged snapshot.
                        let snapshot_id = new_snapshot_id();
                        for page in 0..2u32 {
                            let items = (0..2)
                                .map(|i| {
                                    let mut item = Item::new(
                                        ItemKey::new(ctx.instance.clone(), format!("p{page}-i{i}")),
                                        EventKind::Message,
                                    );
                                    item.title = format!("page {page} item {i}");
                                    item
                                })
                                .collect();
                            let batch = SyncBatch::new(
                                ctx.instance.clone(),
                                Some(snapshot_id.clone()),
                                items,
                                vec![],
                                None,
                            )
                            .expect("batch within cap");
                            out.send(PluginOutput::Batch(batch)).await.ok();
                        }
                        out.send(PluginOutput::SnapshotDone {
                            instance: ctx.instance.clone(),
                            snapshot_id,
                            cursor: Some({
                                let mut c = Cursor::new();
                                c.set("marker", format!("r{refreshed}"));
                                c
                            }),
                        })
                        .await
                        .ok();
                    }
                }
                ControlMsg::AuthAnswer(_) => {}
                ControlMsg::Shutdown => return Ok(()),
            }
        }
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn refresh_runs_a_snapshot_and_shutdown_terminates_the_task() {
    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(32);

    let task = tokio::spawn(async move {
        EchoPlugin
            .run(PluginContext::new("echo-test"), control, out_tx)
            .await
    });

    // Supervisor sends Refresh; expect two batches then SnapshotDone.
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let mut saw_snapshot_done = false;
    let mut batches = 0;
    // Drain with a deadline; paused time + timeout keeps it deterministic.
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(output) = out_rx.recv().await {
            match output {
                PluginOutput::Batch(b) => {
                    batches += 1;
                    assert_eq!(b.instance, "echo-test");
                    assert_eq!(b.items.len(), 2);
                    let sid = b.snapshot_id.expect("snapshot pages carry an id");
                    assert!(!sid.is_empty());
                }
                PluginOutput::SnapshotDone {
                    instance,
                    snapshot_id,
                    cursor,
                } => {
                    assert_eq!(instance, "echo-test");
                    assert_eq!(
                        cursor.expect("done carries a cursor").get_str("marker"),
                        Some("r1")
                    );
                    // Same id used for the run's pages, fresh every run.
                    assert_eq!(snapshot_id.len(), 36); // canonical UUID
                    saw_snapshot_done = true;
                    break;
                }
                _ => unreachable!("echo only emits batch/snapshot-done"),
            }
        }
    })
    .await
    .expect("plugin responded within deadline");
    assert_eq!(batches, 2);
    assert!(saw_snapshot_done);

    // Shutdown terminates the task gracefully with Ok.
    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok")
        .expect("plugin returned Ok(())");

    // Dropping the supervisor side also ends run (channel closed → None).
    let (control_tx2, control2) = tokio::sync::mpsc::channel(32);
    let (out_tx2, _out_rx2) = tokio::sync::mpsc::channel(32);
    let task2 = tokio::spawn(async move {
        EchoPlugin
            .run(PluginContext::new("echo-2"), control2, out_tx2)
            .await
    });
    drop(control_tx2);
    tokio::time::timeout(Duration::from_secs(5), task2)
        .await
        .expect("task2 joins")
        .expect("join ok")
        .expect("closed channel is a graceful Ok");
}

#[tokio::test]
async fn auth_answer_reaches_the_plugin() {
    struct AuthPlugin;
    #[async_trait::async_trait]
    impl SourcePlugin for AuthPlugin {
        fn manifest(&self) -> one_place_sdk::Manifest {
            one_place_sdk::Manifest {
                id: "auth",
                name: "Auth",
            }
        }
        async fn run(
            &self,
            _ctx: PluginContext,
            mut control: one_place_sdk::Control,
            out: tokio::sync::mpsc::Sender<PluginOutput>,
        ) -> Result<(), one_place_sdk::PluginError> {
            if let Some(ControlMsg::AuthAnswer(answer)) = control.recv().await {
                let detail = match answer {
                    one_place_sdk::AuthAnswer::Secret(s) => format!("secret:{s}"),
                    one_place_sdk::AuthAnswer::Redirect(_) => unreachable!(),
                };
                out.send(PluginOutput::Status {
                    instance: "auth-test".into(),
                    status: one_place_sdk::SourceStatus::with_detail(
                        one_place_sdk::SyncState::Healthy,
                        detail,
                    ),
                })
                .await
                .ok();
            }
            Ok(())
        }
    }

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(32);
    let task = tokio::spawn(async move {
        AuthPlugin
            .run(PluginContext::new("auth-test"), control, out_tx)
            .await
    });
    control_tx
        .send(ControlMsg::AuthAnswer(one_place_sdk::AuthAnswer::Secret(
            "tok".into(),
        )))
        .await
        .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("answer within deadline")
        .expect("status emitted");
    match status {
        PluginOutput::Status { status, .. } => {
            assert_eq!(status.detail.as_deref(), Some("secret:tok"));
        }
        _ => panic!("expected status"),
    }
    let _ = task.await;
}
