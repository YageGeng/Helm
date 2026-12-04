//! Start-up shared by the headless tests: a daemon and a core serving a
//! fresh home, seeded through a client, and the app started against it.

#![allow(dead_code, reason = "each test binary uses part of it")]

use std::path::{Path, PathBuf};
use std::process::Command;

use helm_client::CoreClient;
use helm_core::CoreServer;
use helm_daemon::Server;
use helm_protocol::HelmPaths;
use helm_protocol::core::{ClientKind, CoreEndpoint};
use helm_store::Store;
use nsh_core::element::Root;
use nsh_core::prelude::{Size, px};
use nsh_engine::EngineConfig;
use nsh_testing::Headless;

/// The runtime serving the core and daemon, and the home they serve.
/// The runtime is dropped without waiting for blocking threads, since a
/// shell left open (a failed step) would keep its PTY reader blocked and
/// the test from ending.
pub struct Served {
    runtime: Option<tokio::runtime::Runtime>,
    pub paths: HelmPaths,
}

impl Drop for Served {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Runs `git` in `dir`; the test fails if it fails.
pub fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Makes `dir` a git repository whose one commit holds a `README.md`
/// reading `readme`.
pub fn git_repo(dir: &Path, readme: &str) {
    std::fs::create_dir_all(dir).expect("repo dir");
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.invalid"]);
    git(dir, &["config", "user.name", "Helm test"]);
    std::fs::write(dir.join("README.md"), readme).expect("readme");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

/// Serves a daemon and a core in a fresh home named after `name`, then
/// runs `seed` with a client of the core and the home's path.
pub fn serve(
    name: &str,
    seed: impl AsyncFnOnce(CoreClient, PathBuf),
) -> Served {
    let runtime = tokio::runtime::Runtime::new().expect("runtime starts");
    let home = std::env::temp_dir()
        .join(format!("helm-app-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let paths = HelmPaths::new(home.clone());
    let core_paths = paths.clone();
    runtime.block_on(async move {
        let daemon = Server::bind(&core_paths.daemon_socket(), "test")
            .await
            .expect("daemon binds");
        tokio::spawn(daemon.run(std::future::pending()));
        let server = CoreServer::bind(&core_paths, "test")
            .await
            .expect("core binds");
        let store = Store::open(&core_paths.database())
            .await
            .expect("store opens");
        tokio::spawn(server.run(store, std::future::pending()));
        let bytes = std::fs::read(core_paths.core_file()).expect("core.json");
        let endpoint: CoreEndpoint =
            serde_json::from_slice(&bytes).expect("core.json parses");
        let (client, _) = CoreClient::connect(&endpoint, ClientKind::Desktop)
            .await
            .expect("seed client connects");
        seed(client, home).await;
    });
    Served {
        runtime: Some(runtime),
        paths,
    }
}

/// Starts the app headless against `served`, in a desktop-sized window.
pub fn start_app(served: &Served) -> Headless {
    // SAFETY: set before the app starts and before any other thread of
    // the test reads the environment; each test file holds one test.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var(helm_protocol::HOME_ENV, served.paths.home());
    }
    let mut app =
        Headless::start(EngineConfig::new(Root::of::<helm_app::App>()))
            .expect("app starts headless");
    // A desktop window, not the phone-sized default.
    app.set_viewport(Size::new(px(1280.0), px(800.0)))
        .expect("window sized");
    app
}
