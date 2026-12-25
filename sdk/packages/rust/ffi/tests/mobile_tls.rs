//! Host CI checks the selected WebSocket transport for each release target.
//! The same test binary can also register against a test engine over WSS.

#[cfg(not(any(target_os = "ios", target_os = "android")))]
#[test]
fn websocket_roots_follow_the_ffi_target() {
    for (target, bundled) in [
        ("aarch64-apple-ios", true),
        ("aarch64-apple-ios-sim", true),
        ("x86_64-apple-ios", true),
        ("aarch64-linux-android", true),
        ("armv7-linux-androideabi", true),
        ("x86_64-linux-android", true),
        ("aarch64-apple-darwin", false),
        ("x86_64-unknown-linux-gnu", false),
    ] {
        // Inspect the copy under iii-sdk. The FFI feature could otherwise
        // land on a different version, or reqwest could supply unrelated roots.
        let output = std::process::Command::new(env!("CARGO"))
            .args([
                "tree",
                "--locked",
                "-p",
                "iii-sdk-ffi",
                "--target",
                target,
                "--edges",
                "normal",
                "--depth",
                "2",
                "--prefix",
                "depth",
                "--no-dedupe",
                "--format",
                "{p}|{f}",
            ])
            .output()
            .expect("run cargo tree");
        assert!(
            output.status.success(),
            "{target}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let tree = String::from_utf8(output.stdout).unwrap();
        let features = tree
            .lines()
            .skip_while(|line| !line.starts_with("1iii-sdk "))
            .skip(1)
            .take_while(|line| line.starts_with('2'))
            .find(|line| line.starts_with("2tokio-tungstenite "))
            .and_then(|line| line.rsplit_once('|'))
            .unwrap_or_else(|| panic!("{target}: missing iii-sdk WebSocket transport"))
            .1;
        let enabled = |feature| features.split(',').any(|f| f == feature);
        assert!(
            enabled("rustls-tls-native-roots"),
            "{target}: missing native roots"
        );
        assert_eq!(
            enabled("rustls-tls-webpki-roots"),
            bundled,
            "{target}: unexpected bundled roots setting for iii-sdk's WebSocket transport"
        );
    }
}

#[test]
#[ignore = "requires III_TEST_WSS_URL pointing to a dedicated TLS test engine"]
fn register_over_wss() {
    let url = std::env::var("III_TEST_WSS_URL").expect("set III_TEST_WSS_URL");
    assert!(url.starts_with("wss://"), "expected a wss:// URL");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let worker = iii_ffi::Worker::connect(url, iii_ffi::WorkerOptions::default()).unwrap();
        let registered = worker.wait_until_registered(15_000).await;
        worker.shutdown().await;
        registered.expect("register over a trusted WebSocket connection");
    });
}
