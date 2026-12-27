use super::*;
use matrix_sdk::{config::RequestConfig, ruma::api::MatrixVersion};
use serde_json::{Value, json};
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::task::Poll;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::timeout;

async fn test_bot(server: &TcpListener) -> Bot {
    let homeserver_url = format!("http://{}", server.local_addr().unwrap());
    let client = Client::builder()
        .homeserver_url(&homeserver_url)
        .proxy(&homeserver_url)
        .server_versions([MatrixVersion::V1_1])
        .request_config(RequestConfig::default().disable_retry())
        .build()
        .await
        .unwrap();
    let session: MatrixSession = serde_json::from_value(json!({
        "user_id": "@bot:example.invalid", "device_id": "TEST", "access_token": "test"
    }))
    .unwrap();
    client.restore_session(session).await.unwrap();

    Bot {
        config: BotConfig {
            login: Login {
                homeserver_url,
                username: "bot".into(),
                password: None,
            },
            name: None,
            allow_list: Some("^@caller:example[.]invalid$".into()),
            state_dir: None,
            command_prefix: Some("!".into()),
            room_size_limit: None,
        },
        sync_token: None,
        client,
        state: Arc::new(Mutex::new(State { help: Vec::new() })),
        help_installed: OnceCell::new(),
        // No session on disk: a successful sync dispatches the command, then
        // the loop exits on the expected persistence error.
        session_file: PathBuf::new(),
    }
}

fn help_request() -> Value {
    json!({
        "next_batch": "next",
        "rooms": {"join": {"!room:example.invalid": {"timeline": {"events": [{
            "type": "m.room.message",
            "event_id": "$help",
            "sender": "@caller:example.invalid",
            "origin_server_ts": 1,
            "content": {"msgtype": "m.text", "body": "!help"}
        }]}}}}
    })
}

#[derive(Default)]
struct Requests {
    syncs: usize,
    replies: Vec<String>,
}

/// A loopback-only fixture driving real SDK handlers, with no login or live homeserver.
async fn failed_start(
    server: &TcpListener,
    start: impl Future<Output = anyhow::Result<()>>,
    message_on_sync: Option<usize>,
) -> Requests {
    let mut requests = Requests::default();
    let serve = async {
        loop {
            let (socket, _) = server.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let mut request_line = line.split_whitespace();
            let method = request_line.next().unwrap().to_owned();
            let target = request_line.next().unwrap();
            let is_sync = target.contains("/sync?");
            let is_send = target.contains("/send/");
            let mut length = 0;
            loop {
                line.clear();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            let (status, response) = match method.as_str() {
                "GET" if is_sync => {
                    requests.syncs += 1;
                    if Some(requests.syncs) == message_on_sync {
                        ("200 OK", help_request())
                    } else {
                        (
                            "403 Forbidden",
                            json!({"errcode": "M_FORBIDDEN", "error": "test"}),
                        )
                    }
                }
                "PUT" if is_send => {
                    let mut body = vec![0; length];
                    socket.read_exact(&mut body).await.unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    requests.replies.push(body["body"].as_str().unwrap().into());
                    ("200 OK", json!({"event_id": "$reply"}))
                }
                _ => panic!("unexpected Matrix request: {method}"),
            };
            let response = response.to_string();
            socket.write_all(format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            ).as_bytes()).await.unwrap();
        }
    };
    let result = timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = start => result,
            _ = serve => unreachable!(),
        }
    })
    .await
    .expect("synthetic sync did not finish");
    assert!(result.is_err(), "the scripted start must end on an error");
    requests
}

async fn assert_help_entries(bot: &Bot, expected: &[&str]) {
    let state = bot.state.lock().await;
    let commands: Vec<_> = state
        .help
        .iter()
        .map(|help| help.command.as_str())
        .collect();
    assert_eq!(commands, expected);
}

#[tokio::test]
async fn automatic_help_is_installed_once_across_restarts_and_retries() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bot = test_bot(&server).await;

    for _ in 0..2 {
        let requests = failed_start(&server, bot.run(), None).await;
        assert_eq!(requests.syncs, 1);
    }

    bot.register_text_command("late", None, Some("Late command".into()), |_, _, _| async {
        Ok(())
    })
    .await;
    let requests = failed_start(
        &server,
        bot.run_with_retry(RetryConfig {
            delay: Duration::ZERO,
            max_retries: Some(3),
        }),
        Some(3),
    )
    .await;
    assert_eq!(requests.syncs, 3);
    assert_eq!(requests.replies.len(), 1, "one SDK handler should reply");
    assert!(requests.replies[0].contains("`!late` - Late command"));
    assert_help_entries(&bot, &["help", "late"]).await;

    let other = test_bot(&server).await;
    let requests = failed_start(
        &server,
        other.run_with_retry(RetryConfig {
            delay: Duration::ZERO,
            max_retries: Some(1),
        }),
        None,
    )
    .await;
    assert_eq!(requests.syncs, 1);
    assert_help_entries(&other, &["help"]).await;
    let requests = failed_start(&server, other.run(), Some(1)).await;
    assert_eq!(requests.replies.len(), 1);
    assert_help_entries(&other, &["help"]).await;
}

#[tokio::test]
async fn cancelled_help_initialization_can_be_restarted() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bot = test_bot(&server).await;

    {
        let _state = bot.state.lock().await;
        let mut start = pin!(bot.run());
        // Force registration to block on the help-state lock, then drop the start.
        poll_fn(|cx| {
            assert!(start.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }
    assert_help_entries(&bot, &[]).await;

    let requests = failed_start(&server, bot.run(), Some(1)).await;
    assert_eq!(requests.replies.len(), 1);
    assert_help_entries(&bot, &["help"]).await;
}
