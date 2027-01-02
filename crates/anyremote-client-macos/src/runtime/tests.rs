use super::*;

#[test]
fn embedded_client_spawns_snapshots_and_shuts_down_cleanly() {
    let cfg = MacClientConfig {
        address: "127.0.0.1:24946".parse().unwrap(),
        identity_path: PathBuf::from("/nonexistent/identity.json"),
        device_name: Some("MacBook-Test".into()),
        modifier_policy: ModifierPolicy::SwapCommandAndControl,
    };
    let client = MacEmbeddedClient::spawn(cfg, |_| {}).unwrap();
    assert!(client.is_alive());
    let snap = client.snapshot();
    assert!(!snap.connected);
    assert!(snap.windows.is_empty());
    drop(client);
}
