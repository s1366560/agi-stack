use super::*;

#[tokio::test]
async fn cancelled_window_read_drains_late_reply_and_preserves_other_sessions() {
    let helper = Helper::new("defer_read");
    let client = Arc::new(helper.client(Duration::from_secs(3)));
    let task = {
        let client = client.clone();
        tokio::spawn(async move { client.request("getState", json!({})).await })
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        while !helper.root.join("read_pending").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    client
        .request("flush_observation", json!({}))
        .await
        .unwrap();
    assert!(client.request("list_apps", json!({})).await.is_ok());
    assert_eq!(helper.count("pids"), 1);
    client.shutdown().await;
}
