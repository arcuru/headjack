use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use headjack::{BotConfig, Login, RetryConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::timeout;

struct Homeserver {
    listener: TcpListener,
    state: tempfile::TempDir,
}

impl Homeserver {
    async fn new(token: Option<&str>) -> Self {
        let server = Self {
            listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
            state: tempfile::tempdir().unwrap(),
        };
        let mut session = json!({
            "client_session": {
                "homeserver": server.url(),
                "db_path": "",
                "passphrase": ""
            },
            "user_session": {
                "user_id": "@bot:example.org",
                "device_id": "TEST",
                "access_token": "synthetic"
            }
        });
        if let Some(token) = token {
            session["sync_token"] = json!(token);
        }
        std::fs::write(server.session_file(), session.to_string()).unwrap();
        server
    }

    fn url(&self) -> String {
        format!("http://{}", self.listener.local_addr().unwrap())
    }

    fn config(&self) -> BotConfig {
        BotConfig {
            login: Login {
                homeserver_url: self.url(),
                username: "bot".into(),
                password: None,
            },
            name: None,
            allow_list: None,
            state_dir: Some(self.state.path().to_str().unwrap().into()),
            command_prefix: None,
            room_size_limit: None,
        }
    }

    fn session_file(&self) -> PathBuf {
        self.state.path().join("session")
    }

    fn assert_saved(&self, token: &str) {
        let session: Value =
            serde_json::from_slice(&std::fs::read(self.session_file()).unwrap()).unwrap();
        assert_eq!(session["sync_token"], token);
    }

    // Each step is (expected since, next_batch). None for next_batch returns a Matrix error.
    async fn run(&self, steps: &[(Option<&str>, Option<&str>)], bot: impl Future<Output = ()>) {
        timeout(Duration::from_secs(10), async {
            tokio::join!(self.serve(steps), bot);
        })
        .await
        .expect("scripted sync did not complete");
    }

    async fn serve(&self, steps: &[(Option<&str>, Option<&str>)]) {
        let mut steps = steps.iter().peekable();
        while steps.peek().is_some() {
            let (socket, _) = self.listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let mut request = line.split_whitespace();
            assert_eq!(request.next(), Some("GET"));
            let target = request.next().unwrap();
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            let (status, body) = if path == "/_matrix/client/versions" {
                ("200 OK", json!({"versions": ["v1.11"]}))
            } else {
                assert_eq!(path, "/_matrix/client/v3/sync");
                let (since, batch) = steps.next().unwrap();
                let actual = query.split('&').find_map(|arg| arg.strip_prefix("since="));
                assert_eq!(actual, *since, "unexpected /sync since");
                match batch {
                    Some(batch) => ("200 OK", json!({"next_batch": batch})),
                    None => (
                        "400 Bad Request",
                        json!({"errcode": "M_UNKNOWN", "error": "scripted sync failure"}),
                    ),
                }
            };
            // Consume the headers before closing the connection after our response.
            loop {
                line.clear();
                if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let body = body.to_string();
            socket
                .get_mut()
                .write_all(
                    format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes(),
                )
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
async fn manual_restart_uses_saved_batch() {
    let server = Homeserver::new(Some("A")).await;
    server
        .run(
            &[
                (Some("A"), Some("B")),
                (Some("B"), None),
                (Some("B"), None),
                (Some("B"), Some("C")),
            ],
            async {
                let mut bot = server.config().login().await.unwrap();
                assert!(bot.run().await.is_err());
                server.assert_saved("B");
                assert!(bot.run().await.is_err());
                server.assert_saved("B");
                assert_eq!(bot.sync_once().await.unwrap(), "C");
                server.assert_saved("C");
            },
        )
        .await;
}

#[tokio::test]
async fn retry_restart_uses_saved_batch() {
    let server = Homeserver::new(Some("A")).await;
    server
        .run(
            &[(Some("A"), Some("B")), (Some("B"), None), (Some("B"), None)],
            async {
                let bot = server.config().login().await.unwrap();
                let result = bot
                    .run_with_retry(RetryConfig {
                        delay: Duration::ZERO,
                        max_retries: Some(2),
                    })
                    .await;
                assert!(result.is_err());
                server.assert_saved("B");
            },
        )
        .await;
}

#[tokio::test]
async fn fresh_loop_starts_without_since() {
    let server = Homeserver::new(None).await;
    server
        .run(&[(None, Some("B")), (Some("B"), None)], async {
            let bot = server.config().login().await.unwrap();
            assert!(bot.run().await.is_err());
            server.assert_saved("B");
        })
        .await;
}

#[tokio::test]
async fn failed_save_preserves_loop_and_sync_once_semantics() {
    let server = Homeserver::new(Some("A")).await;
    let path = server.session_file();
    let permissions = std::fs::metadata(&path).unwrap().permissions();
    let mut read_only = permissions.clone();
    read_only.set_readonly(true);
    std::fs::set_permissions(&path, read_only).unwrap();

    server
        .run(
            &[
                (Some("A"), Some("B")),
                (Some("A"), Some("C")),
                (Some("C"), Some("D")),
            ],
            async {
                let mut bot = server.config().login().await.unwrap();
                let error = bot.run().await.unwrap_err();
                assert!(matches!(
                    error.downcast_ref::<matrix_sdk::Error>(),
                    Some(matrix_sdk::Error::UnknownError(_))
                ));
                server.assert_saved("A");

                let error = bot.sync_once().await.unwrap_err();
                assert_eq!(
                    error.downcast_ref::<std::io::Error>().unwrap().kind(),
                    std::io::ErrorKind::PermissionDenied
                );
                server.assert_saved("A");
                std::fs::set_permissions(&path, permissions).unwrap();

                assert_eq!(bot.sync_once().await.unwrap(), "D");
                server.assert_saved("D");
            },
        )
        .await;
}
