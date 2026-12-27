use std::{fs, io, path::Path};

use headjack::{BotConfig, Login};
use matrix_sdk::ClientBuildError;
use tempfile::tempdir;

fn config(state_dir: &Path) -> BotConfig {
    BotConfig {
        login: Login {
            // If fresh login reaches client construction it fails locally, before prompting.
            homeserver_url: "not a URL".into(),
            username: "fixture".into(),
            password: None,
        },
        name: None,
        allow_list: None,
        state_dir: Some(state_dir.to_str().unwrap().into()),
        command_prefix: None,
        room_size_limit: None,
    }
}

#[tokio::test]
async fn missing_session_parent_is_reported_before_client_build() {
    let temp = tempdir().unwrap();
    let parent = temp.path().join("missing/nested");

    let error = config(&parent).login().await.unwrap_err();
    let message = error.to_string();
    assert!(message.contains(parent.to_str().unwrap()), "{error:#}");
    assert!(message.contains("create it"), "{error:#}");
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::NotFound
    );
    assert!(!parent.exists());
}

#[tokio::test]
async fn regular_file_session_parent_is_reported_before_client_build() {
    let temp = tempdir().unwrap();
    let parent = temp.path().join("file");
    fs::write(&parent, b"fixture").unwrap();

    let error = config(&parent).login().await.unwrap_err();
    let message = error.to_string();
    assert!(message.contains(parent.to_str().unwrap()), "{error:#}");
    assert!(message.contains("not a directory"), "{error:#}");
    assert!(message.contains("set BotConfig::state_dir"), "{error:#}");
}

#[tokio::test]
async fn existing_session_parent_without_session_starts_fresh_login() {
    let temp = tempdir().unwrap();

    let error = config(temp.path()).login().await.unwrap_err();
    assert!(
        matches!(error.downcast_ref(), Some(ClientBuildError::Url(_))),
        "{error:#}"
    );
}

#[tokio::test]
async fn existing_session_restores_without_fresh_login() {
    let temp = tempdir().unwrap();
    fs::write(
        temp.path().join("session"),
        r#"{
            "client_session": {
                "homeserver": "https://example.invalid",
                "db_path": "",
                "passphrase": ""
            },
            "user_session": {
                "user_id": "@fixture:example.invalid",
                "device_id": "FIXTURE",
                "access_token": "fixture-only"
            }
        }"#,
    )
    .unwrap();

    let bot = config(temp.path()).login().await.unwrap();
    assert_eq!(
        bot.client().user_id().unwrap().as_str(),
        "@fixture:example.invalid"
    );
}

#[tokio::test]
async fn malformed_session_does_not_fall_through_to_fresh_login() {
    let temp = tempdir().unwrap();
    fs::write(temp.path().join("session"), "not JSON").unwrap();

    let error = config(temp.path()).login().await.unwrap_err();
    assert!(error.is::<serde_json::Error>(), "{error:#}");
}
