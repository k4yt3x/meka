use super::*;

/// `meka schedule cancel` reaches a row this build cannot decode: every listing skips it, and
/// the store's warning about it names this command as the way to cancel it.
#[tokio::test]
async fn the_cli_cancels_a_schedule_this_build_cannot_decode() {
    let manager = meka_store::Store::for_test().await;
    let session = manager
        .create_session(None, "p".to_string())
        .await
        .expect("session");
    let id = uuid::Uuid::new_v4().to_string();
    let (row_id, row_session) = (id.clone(), session.to_string());
    let connection = manager.schedule_store().connection.clone();
    connection
        .call(move |connection| {
            connection.execute(
                "INSERT INTO schedules (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) VALUES (?1, ?2, 'bogus', 'nothing this build reads', 'p', ?3, ?3)",
                rusqlite::params![row_id, row_session, chrono::Utc::now().to_rfc3339()],
            )
        })
        .await
        .expect("a row no build decodes");

    let (runtime, _directory) = commands_runtime(&manager);
    cancel(&runtime, &id[..8])
        .await
        .expect("cancel resolves the stored id");
    let left: i64 = connection
        .call(move |connection| {
            connection.query_row(
                "SELECT count(*) FROM schedules WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
        })
        .await
        .expect("count");
    assert_eq!(left, 0, "the row is gone");
}

/// A process made for a command over `store`, as `main` makes one, on an installation with no
/// `config.toml`; the directory lives as long as the process is used.
fn commands_runtime(store: &meka_store::Store) -> (Runtime, tempfile::TempDir) {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let config = meka_base::config::ResolvedConfig::resolve(
        meka_base::config::CliOverrides::default(),
        &meka_base::config::Environment::default(),
        &meka_base::paths::Directories::new(Some(directory.path().to_path_buf()), None),
    );
    (Runtime::for_commands(config, store.clone()), directory)
}
