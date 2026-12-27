use std::time::Duration;

use headjack::Tags;
use matrix_sdk::{
    Client,
    authentication::matrix::MatrixSession,
    config::RequestConfig,
    reqwest,
    ruma::{api::MatrixVersion, room_id},
};
use serde_json::{Map, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

// Feed an SDK room snapshot over loopback and record every tag mutation it sends.
async fn edit_tags(
    snapshot: &[&str],
    namespace: &str,
    remove: &[&str],
    add: &str,
) -> (Vec<String>, Vec<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let room_id = room_id!("!room:example.invalid");
    let snapshot = snapshot
        .iter()
        .map(|&tag| (tag.to_owned(), json!({})))
        .collect::<Map<_, _>>();
    let sync = json!({
        "next_batch": "batch",
        "rooms": {"join": {room_id.as_str(): {"account_data": {"events": [
            {"type": "m.tag", "content": {"tags": snapshot}}
        ]}}}}
    })
    .to_string();

    let mut writes = Vec::new();
    let serve = async {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let mut request = line.split_whitespace();
            let method = request.next().unwrap();
            let path = request.next().unwrap().split('?').next().unwrap();
            let response = match (method, path) {
                ("GET", "/_matrix/client/v3/sync") => sync.as_str(),
                ("PUT" | "DELETE", path) => {
                    let (_, tag) = path.split_once("/tags/").expect("expected a tag request");
                    writes.push(format!("{method} {tag}"));
                    "{}"
                }
                _ => panic!("unexpected request: {method} {path}"),
            };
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
            socket.read_exact(&mut vec![0; length]).await.unwrap();
            socket.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            ).as_bytes()).await.unwrap();
        }
    };
    let edit = async {
        let client = Client::builder()
            .homeserver_url(format!("http://{}", listener.local_addr().unwrap()))
            .http_client(reqwest::Client::builder().no_proxy().build().unwrap())
            .server_versions([MatrixVersion::V1_1])
            .request_config(RequestConfig::default().disable_retry())
            .build()
            .await
            .unwrap();
        let session: MatrixSession = serde_json::from_value(json!({
            "user_id": "@bot:example.invalid", "device_id": "TEST", "access_token": "synthetic"
        }))
        .unwrap();
        client.restore_session(session).await.unwrap();
        client.sync_once(Default::default()).await.unwrap();
        let room = client.get_room(room_id).unwrap();
        let mut tags = Tags::new(&room, namespace).await;
        let mut read = tags.tags().clone();
        read.sort();
        for tag in remove {
            tags.remove(tag);
        }
        tags.add(add);
        tags.sync().await;
        read
    };
    let read = timeout(Duration::from_secs(5), async {
        tokio::select! {
            read = edit => read,
            _ = serve => unreachable!(),
        }
    })
    .await
    .expect("room tag edit did not finish");
    writes.sort();
    (read, writes)
}

#[tokio::test]
async fn namespaced_flush_excludes_siblings_and_preserves_dotted_suffixes() {
    let (read, writes) = edit_tags(
        &[
            "org.bot",
            "org.bot2",
            "org.bot.old",
            "org.bot2.keep",
            "org.bot.sub.x",
            "org.bot..dot",
        ],
        "org.bot",
        &["old", "sub.x", ".dot"],
        ".new.sub",
    )
    .await;
    assert_eq!(
        writes,
        [
            "DELETE org.bot..dot",
            "DELETE org.bot.old",
            "DELETE org.bot.sub.x",
            "PUT org.bot..new.sub",
        ]
    );
    assert_eq!(read, [".dot", "old", "sub.x"]);
}

#[tokio::test]
async fn raw_flush_preserves_whole_tag_keys() {
    let (read, writes) = edit_tags(
        &[".raw", "m.favourite"],
        "",
        &[".raw", "m.favourite"],
        ".new",
    )
    .await;
    assert_eq!(writes, ["DELETE .raw", "DELETE m.favourite", "PUT .new"]);
    assert_eq!(read, [".raw", "m.favourite"]);
}
