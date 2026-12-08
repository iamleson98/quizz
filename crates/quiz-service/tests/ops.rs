//! Retention with a movable clock, snapshots, and the internal listener.

mod common;

use axum::http::StatusCode;
use common::*;
use quiz_service::auth::Role;
use quiz_service::game::store::{DbStore, GameStore};
use quiz_service::repo::games::{AnswerWrite, Batch, NewGame, PlayerWrite};
use quiz_service::repo::running::RunningRow;
use quiz_service::retention::{self, KEPT_QUIZ_TTL_MS, RESULTS_TTL_MS, UNKEPT_QUIZ_TTL_MS};
use quiz_service::server::{internal_router, public_router};
use quiz_service::snapshot::{Outcome, Snapshotter};
use quiz_service::state::AppState;
use quiz_service::telemetry;
use serde_json::{Value, json};
use std::time::Duration;

const DAY: i64 = 24 * 60 * 60 * 1000;

/// Times are read from the real clock plus the test's offset: allow the
/// seconds a slow test run takes.
fn near(a: i64, b: i64) {
    assert!((a - b).abs() < 5_000, "{a} is not near {b}");
}

async fn quiz_count(state: &AppState) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM quizzes")
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn game_count(state: &AppState) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM games")
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

/// A finished game with two players and two answers, written the way the
/// engine writes them.
async fn play_game(state: &AppState, quiz: &Value, host: &str) -> i64 {
    let store = DbStore {
        state: state.clone(),
    };
    let quiz_id: i64 = quiz["id"].as_str().unwrap().parse().unwrap();
    let question_id: i64 = quiz["questions"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let game_id = quiz_service::ids::new_id();
    let now = state.now_ms();
    store
        .create_game(NewGame {
            id: game_id,
            quiz_id,
            session_id: "s1".into(),
            class_id: "c1".into(),
            host_id: host.into(),
            started_at: now,
            mode: 0,
        })
        .await
        .unwrap();
    let (p1, p2) = (quiz_service::ids::new_id(), quiz_service::ids::new_id());
    let player = |id, user: &str, score| PlayerWrite {
        id,
        user_id: Some(user.into()),
        name: format!("Name {user}"),
        joined_at: now,
        score,
        total_ms: 4000,
        correct_count: 1,
        answered: 1,
        best_streak: 1,
    };
    let answer = |player_id, points| AnswerWrite {
        id: quiz_service::ids::new_id(),
        player_id,
        question_id,
        selected: vec![1],
        correct: true,
        credit: 1.0,
        points,
        bonus: 0,
        time_ms: 4000,
    };
    store
        .write(Batch {
            game_id,
            players: vec![player(p1, "student1", 900), player(p2, "student2", 700)],
            answers: vec![answer(p1, 900), answer(p2, 700)],
            ended_at: Some(now),
        })
        .await
        .unwrap();
    game_id
}

#[tokio::test]
async fn kept_and_unkept_quizzes_expire_after_90_and_7_days_of_not_being_used() {
    let state = setup().await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    let unkept = post(&router, "/v1/quizzes", &t, {
        let mut b = quiz_body("quick");
        b["kept"] = json!(false);
        b
    })
    .await
    .body;
    let kept = post(&router, "/v1/quizzes", &t, quiz_body("bank"))
        .await
        .body;
    let (u_id, k_id) = (unkept["id"].as_str().unwrap(), kept["id"].as_str().unwrap());

    assert_eq!(unkept["kept"], false);
    assert_eq!(
        unkept["expiresAt"].as_i64().unwrap() - unkept["createdAt"].as_i64().unwrap(),
        UNKEPT_QUIZ_TTL_MS
    );
    assert_eq!(
        kept["expiresAt"].as_i64().unwrap() - kept["createdAt"].as_i64().unwrap(),
        KEPT_QUIZ_TTL_MS
    );

    // nothing goes early
    state.clock.advance_ms(6 * DAY);
    assert_eq!(
        retention::sweep(&state, state.now_ms())
            .await
            .unwrap()
            .quizzes,
        0
    );

    // looking at a quiz is not a use: its expiry stays where it was
    let before = get(&router, &format!("/v1/quizzes/{u_id}"), &t).await.body["expiresAt"].clone();
    state.clock.advance_ms(DAY / 2);
    let after = get(&router, &format!("/v1/quizzes/{u_id}"), &t).await.body["expiresAt"].clone();
    assert_eq!(before, after, "viewing does not move the expiry");
    get(&router, "/v1/quizzes", &t).await;

    // an edit is a use: it moves the expiry a full period on
    put(
        &router,
        &format!("/v1/quizzes/{k_id}"),
        &t,
        quiz_body("bank, edited"),
    )
    .await;
    let moved = get(&router, &format!("/v1/quizzes/{k_id}"), &t).await.body["expiresAt"]
        .as_i64()
        .unwrap();
    near(moved, state.now_ms() + KEPT_QUIZ_TTL_MS);

    // day 8: the unkept quiz that was never used again is gone
    state.clock.advance_ms(2 * DAY);
    let swept = retention::sweep(&state, state.now_ms()).await.unwrap();
    assert_eq!(swept.quizzes, 1);
    assert_eq!(
        get(&router, &format!("/v1/quizzes/{u_id}"), &t)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&router, &format!("/v1/quizzes/{k_id}"), &t)
            .await
            .status,
        StatusCode::OK
    );

    // the kept one lives 90 days after its last use, not before
    state.clock.advance_ms(87 * DAY);
    assert_eq!(
        retention::sweep(&state, state.now_ms())
            .await
            .unwrap()
            .quizzes,
        0,
        "day 89 of its period"
    );
    state.clock.advance_ms(2 * DAY);
    assert_eq!(
        retention::sweep(&state, state.now_ms())
            .await
            .unwrap()
            .quizzes,
        1
    );
    assert_eq!(quiz_count(&state).await, 0);
}

#[tokio::test]
async fn keeping_switches_the_period_both_ways_and_starting_a_game_is_a_use() {
    let state = setup().await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    let quiz = post(&router, "/v1/quizzes", &t, quiz_body("q")).await.body;
    let id = quiz["id"].as_str().unwrap();
    let uri = format!("/v1/quizzes/{id}/kept");

    state.clock.advance_ms(3 * DAY);
    let letgo = put(&router, &uri, &t, json!({ "kept": false })).await;
    assert_eq!(letgo.status, StatusCode::OK);
    assert_eq!(letgo.body["kept"], false);
    near(
        letgo.body["expiresAt"].as_i64().unwrap(),
        state.now_ms() + UNKEPT_QUIZ_TTL_MS,
    );

    state.clock.advance_ms(DAY);
    let keep = put(&router, &uri, &t, json!({ "kept": true })).await;
    near(
        keep.body["expiresAt"].as_i64().unwrap(),
        state.now_ms() + KEPT_QUIZ_TTL_MS,
    );

    // a game started on an unkept quiz moves its 7 days
    put(&router, &uri, &t, json!({ "kept": false })).await;
    let full = get(&router, &format!("/v1/quizzes/{id}"), &t).await.body;
    state.clock.advance_ms(5 * DAY);
    let store = DbStore {
        state: state.clone(),
    };
    store
        .create_game(NewGame {
            id: quiz_service::ids::new_id(),
            quiz_id: id.parse().unwrap(),
            session_id: "s".into(),
            class_id: "c".into(),
            host_id: "teacher1".into(),
            started_at: state.now_ms(),
            mode: 0,
        })
        .await
        .unwrap();
    let used = get(&router, &format!("/v1/quizzes/{id}"), &t).await.body;
    near(
        used["expiresAt"].as_i64().unwrap(),
        state.now_ms() + UNKEPT_QUIZ_TTL_MS,
    );
    assert!(used["expiresAt"].as_i64().unwrap() > full["expiresAt"].as_i64().unwrap());
}

#[tokio::test]
async fn results_expire_90_days_after_the_game_while_the_quiz_stays() {
    let state = setup().await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    let quiz = post(&router, "/v1/quizzes", &t, quiz_body("q")).await.body;
    let id = quiz["id"].as_str().unwrap();
    let ended = state.now_ms();
    play_game(&state, &quiz, "teacher1").await;

    let games = get(&router, &format!("/v1/quizzes/{id}/games"), &t).await;
    assert_eq!(games.body[0]["players"][0]["name"], "Name student1");
    assert_eq!(games.body[0]["players"][0]["rank"], 1);
    assert_eq!(games.body[0]["questions"][0]["answeredCount"], 2);
    near(
        games.body[0]["expiresAt"].as_i64().unwrap(),
        ended + RESULTS_TTL_MS,
    );

    // day 80: the teacher uses the quiz again, so it stays past the results
    state.clock.advance_ms(80 * DAY);
    put(
        &router,
        &format!("/v1/quizzes/{id}"),
        &t,
        quiz_body("q again"),
    )
    .await;
    state.clock.advance_ms(11 * DAY);
    let swept = retention::sweep(&state, state.now_ms()).await.unwrap();
    assert_eq!((swept.quizzes, swept.games), (0, 1));
    assert_eq!(quiz_count(&state).await, 1, "the quiz stays");
    assert_eq!(
        get(&router, &format!("/v1/quizzes/{id}/games"), &t)
            .await
            .body,
        json!([])
    );
    let leftovers: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM players) + (SELECT COUNT(*) FROM answers)",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(leftovers, 0, "players and answers go with their game");
}

#[tokio::test]
async fn deleting_a_quiz_deletes_its_games_at_once() {
    let state = setup().await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    let quiz = post(&router, "/v1/quizzes", &t, quiz_body("q")).await.body;
    play_game(&state, &quiz, "teacher1").await;
    assert_eq!(game_count(&state).await, 1);
    delete(
        &router,
        &format!("/v1/quizzes/{}", quiz["id"].as_str().unwrap()),
        &t,
    )
    .await;
    assert_eq!(game_count(&state).await, 0);
}

#[tokio::test]
async fn the_sweep_runs_at_startup_and_closes_games_the_last_process_left_running() {
    let state = setup().await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    let old = post(&router, "/v1/quizzes", &t, {
        let mut b = quiz_body("old");
        b["kept"] = json!(false);
        b
    })
    .await
    .body;
    let fresh = post(&router, "/v1/quizzes", &t, quiz_body("fresh"))
        .await
        .body;
    // a game that never ended (the service died mid-lesson)
    let store = DbStore {
        state: state.clone(),
    };
    store
        .create_game(NewGame {
            id: quiz_service::ids::new_id(),
            quiz_id: fresh["id"].as_str().unwrap().parse().unwrap(),
            session_id: "s".into(),
            class_id: "c".into(),
            host_id: "teacher1".into(),
            started_at: state.now_ms(),
            mode: 0,
        })
        .await
        .unwrap();
    state.clock.advance_ms(8 * DAY);

    retention::spawn(state.clone());
    for _ in 0..100 {
        if quiz_count(&state).await == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        quiz_count(&state).await,
        1,
        "the old unkept quiz went at startup"
    );
    assert_eq!(
        get(
            &router,
            &format!("/v1/quizzes/{}", old["id"].as_str().unwrap()),
            &t
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM games WHERE ended_at IS NULL")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(
        open, 0,
        "the orphaned game was closed and now has its own countdown"
    );
}

#[tokio::test]
async fn forgetting_a_person_deletes_their_quizzes_and_blanks_them_in_others_results() {
    let state = setup().await;
    let router = public_router(state.clone());
    let internal = internal_router(state.clone(), telemetry::init_metrics());
    let teacher = ticket(&state, Role::Teacher, "teacher1");
    let leaving = ticket(&state, Role::Teacher, "leaving-teacher");
    let mine = post(&router, "/v1/quizzes", &teacher, quiz_body("mine"))
        .await
        .body;
    post(&router, "/v1/quizzes", &leaving, quiz_body("theirs")).await;
    play_game(&state, &mine, "teacher1").await;

    let no_key = call(
        &internal,
        "POST",
        "/internal/users/student1/forget",
        None,
        None,
        &[],
    )
    .await;
    assert_eq!(no_key.status, StatusCode::UNAUTHORIZED);
    let wrong = call(
        &internal,
        "POST",
        "/internal/users/student1/forget",
        None,
        None,
        &[("x-internal-key", "wrong")],
    )
    .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);

    let r = call(
        &internal,
        "POST",
        "/internal/users/student1/forget",
        None,
        None,
        &[("x-internal-key", INTERNAL_KEY)],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, json!({ "quizzes": 0, "players": 1 }));
    let games = get(
        &router,
        &format!("/v1/quizzes/{}/games", mine["id"].as_str().unwrap()),
        &teacher,
    )
    .await
    .body;
    let names: Vec<_> = games[0]["players"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["name"].clone(), p["anonymous"].clone()))
        .collect();
    assert!(names.contains(&(json!(""), json!(true))), "{names:?}");
    assert!(names.contains(&(json!("Name student2"), json!(false))));

    let r = call(
        &internal,
        "POST",
        "/internal/users/leaving-teacher/forget",
        None,
        None,
        &[("x-internal-key", INTERNAL_KEY)],
    )
    .await;
    assert_eq!(r.body, json!({ "quizzes": 1, "players": 0 }));
    assert_eq!(
        get(&router, "/v1/quizzes", &teacher).await.body["total"],
        1,
        "others keep theirs"
    );
    assert_eq!(quiz_count(&state).await, 1, "theirs are gone");
}

#[tokio::test]
async fn a_forgotten_person_cannot_use_a_ticket_that_has_not_expired() {
    let state = setup().await;
    let router = public_router(state.clone());
    let internal = internal_router(state.clone(), telemetry::init_metrics());
    let leaving = ticket(&state, Role::Teacher, "leaving-teacher");
    let other = ticket(&state, Role::Teacher, "teacher1");
    assert_eq!(
        get(&router, "/v1/quizzes", &leaving).await.status,
        StatusCode::OK
    );

    let r = call(
        &internal,
        "POST",
        "/internal/users/leaving-teacher/forget",
        None,
        None,
        &[("x-internal-key", INTERNAL_KEY)],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        post(&router, "/v1/quizzes", &leaving, quiz_body("again"))
            .await
            .status,
        StatusCode::UNAUTHORIZED,
        "the same ticket no longer works"
    );
    assert!(state.rooms.is_forgotten("leaving-teacher"));
    assert_eq!(
        get(&router, "/v1/quizzes", &other).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_quiz_being_edited_does_not_start_a_game_and_a_running_one_is_not_edited() {
    let state = setup().await;
    let editing = state.rooms.begin_edit(7).unwrap();
    assert!(matches!(
        state.rooms.try_begin("s1", "host", 7),
        Err(quiz_service::error::AppError::Conflict(_))
    ));
    assert!(state.rooms.try_begin("s1", "host", 8).is_ok());
    drop(editing);
    assert!(state.rooms.try_begin("s2", "host2", 7).is_ok());
    assert!(state.rooms.begin_edit(7).is_err());
    assert!(state.rooms.begin_edit(9).is_ok());
}

#[tokio::test]
async fn the_internal_listener_serves_probes_and_metrics() {
    let state = setup().await;
    let internal = internal_router(state, telemetry::init_metrics());
    for path in ["/healthz", "/readyz", "/metrics"] {
        let r = call(&internal, "GET", path, None, None, &[]).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
    }
    let health = call(&internal, "GET", "/healthz", None, None, &[]).await;
    assert!(
        health.body["sqlite"].as_str().unwrap().starts_with("3.55"),
        "our custom SQLite"
    );
    for path in ["/v1/quizzes", "/ws"] {
        assert_eq!(
            call(&internal, "GET", path, None, None, &[]).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

/// The gauge's current value from the metrics text.
fn snapshot_gauge() -> f64 {
    telemetry::init_metrics()
        .render()
        .lines()
        .find_map(|l| l.strip_prefix("quiz_snapshot_last_success_seconds "))
        .expect("the gauge is exported")
        .trim()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn snapshots_are_atomic_and_the_gauge_advances_even_when_nothing_changed() {
    telemetry::init_metrics();
    let dir = temp_path("snapshots");
    let state = setup_with(&[("QUIZ_SNAPSHOT_DIR", dir.to_string_lossy().into())]).await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    post(&router, "/v1/quizzes", &t, quiz_body("snapshotted")).await;

    let mut snap = Snapshotter::new(dir.clone());
    assert_eq!(snap.run_once(&state).await.unwrap(), Outcome::Written);
    let file = dir.join("quiz.db");
    assert!(file.exists());
    assert!(
        !dir.join("quiz.db.tmp").exists(),
        "the temporary file is gone after the rename"
    );
    let first = snapshot_gauge();
    let written_at = std::fs::metadata(&file).unwrap().modified().unwrap();

    // the snapshot is a database of its own: open it and read the quiz back
    use sqlx::ConnectOptions;
    use sqlx::sqlite::SqliteConnectOptions;
    let mut conn = SqliteConnectOptions::new()
        .filename(&file)
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let title: String = sqlx::query_scalar("SELECT title FROM quizzes")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(title, "snapshotted");
    drop(conn);

    // an idle interval writes no file but the gauge still moves forward
    state.clock.advance_ms(15 * 60 * 1000);
    assert_eq!(snap.run_once(&state).await.unwrap(), Outcome::Unchanged);
    assert_eq!(
        std::fs::metadata(&file).unwrap().modified().unwrap(),
        written_at,
        "no new file"
    );
    let second = snapshot_gauge();
    assert!(
        second >= first + 15.0 * 60.0 - 1.0,
        "the gauge advanced by an interval: {first} -> {second}"
    );

    // a change is snapshotted at the next interval
    post(&router, "/v1/quizzes", &t, quiz_body("another")).await;
    state.clock.advance_ms(15 * 60 * 1000);
    assert_eq!(snap.run_once(&state).await.unwrap(), Outcome::Written);
    assert!(snapshot_gauge() >= second + 15.0 * 60.0 - 1.0);
}

/// Poll `fut` exactly `polls` times, then drop it unfinished.
async fn cancel_after<F: std::future::Future>(fut: F, polls: usize) {
    let mut fut = Box::pin(fut);
    for _ in 0..polls {
        if futures::poll!(fut.as_mut()).is_ready() {
            return;
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn a_write_transaction_that_is_dropped_midway_leaves_the_connection_clean() {
    // one connection: whatever the cancelled write left behind, the next write
    // gets exactly that connection
    let state = setup_with(&[("QUIZ_POOL_MAX", "1".into()), ("QUIZ_POOL_MIN", "1".into())]).await;
    sqlx::query("CREATE TABLE scratch (tag TEXT NOT NULL)")
        .execute(&state.pool)
        .await
        .unwrap();
    let insert = |tag: String| {
        let state = state.clone();
        async move {
            quiz_service::tx::write_tx(&state, move |conn| {
                let tag = tag.clone();
                Box::pin(async move {
                    sqlx::query("INSERT INTO scratch (tag) VALUES (?1)")
                        .bind(tag)
                        .execute(&mut *conn)
                        .await?;
                    tokio::task::yield_now().await;
                    tokio::task::yield_now().await;
                    Ok(())
                })
            })
            .await
        }
    };
    // cancel at every await point from the pool acquire to just before the
    // commit, then write again on the same pool
    for polls in 1..=14 {
        cancel_after(insert(format!("dropped{polls}")), polls).await;
        tokio::time::timeout(Duration::from_secs(5), insert(format!("after{polls}")))
            .await
            .unwrap_or_else(|_| panic!("the next write hangs after a drop at poll {polls}"))
            .unwrap_or_else(|e| panic!("the next write fails after a drop at poll {polls}: {e}"));
    }
    // and reads on that connection see the newest data, not an old snapshot
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scratch WHERE tag LIKE 'after%'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(after, 14, "every later write landed");
    let in_tx: bool = {
        let mut conn = state.pool.acquire().await.unwrap();
        sqlx::Connection::begin(&mut *conn).await.map(drop).is_ok()
    };
    assert!(in_tx, "the connection is not left inside a transaction");
}

#[tokio::test]
async fn the_database_size_is_measured_with_its_wal() {
    let state = setup().await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    post(&router, "/v1/quizzes", &t, quiz_body("size")).await;
    let size = quiz_service::db::size_bytes(&state.cfg.database_path);
    assert!(size > 4096, "{size}");
    assert_eq!(
        quiz_service::db::size_bytes(std::path::Path::new("/no/such/file")),
        0
    );
}

#[tokio::test]
async fn a_game_with_stored_state_is_not_an_orphan_until_that_state_is_a_day_old() {
    let state = setup().await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    let quiz = post(&router, "/v1/quizzes", &t, quiz_body("q")).await.body;
    let quiz_id: i64 = quiz["id"].as_str().unwrap().parse().unwrap();
    let store = DbStore {
        state: state.clone(),
    };
    let mut ids = Vec::new();
    for room in ["resumable", "lost"] {
        let id = quiz_service::ids::new_id();
        store
            .create_game(NewGame {
                id,
                quiz_id,
                session_id: room.into(),
                class_id: "c".into(),
                host_id: "teacher1".into(),
                started_at: state.now_ms(),
                mode: 0,
            })
            .await
            .unwrap();
        ids.push(id);
    }
    store
        .save_running(RunningRow {
            room: "resumable".into(),
            game_id: ids[0],
            kind: 0,
            version: 1,
            snapshot: b"{}".to_vec(),
            updated_at: state.now_ms(),
        })
        .await
        .unwrap();
    let open = |id: i64| {
        let state = state.clone();
        async move {
            sqlx::query_scalar::<_, Option<i64>>("SELECT ended_at FROM games WHERE id = ?1")
                .bind(id)
                .fetch_optional(&state.pool)
                .await
                .unwrap()
                .is_some_and(|ended_at| ended_at.is_none())
        }
    };

    // at startup, after the stored games were put back: only the one without state is closed
    let closed = retention::close_orphaned_games(&state, state.now_ms())
        .await
        .unwrap();
    assert_eq!(closed, 1);
    assert!(open(ids[0]).await, "the game with a stored state runs on");
    assert!(!open(ids[1]).await);

    // a game that ended before its row was deleted is not given back, and its row goes
    store
        .save_running(RunningRow {
            room: "lost".into(),
            game_id: ids[1],
            kind: 0,
            version: 1,
            snapshot: b"{}".to_vec(),
            updated_at: state.now_ms(),
        })
        .await
        .unwrap();
    let rows = store.load_running().await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.room.as_str()).collect::<Vec<_>>(),
        ["resumable"]
    );
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM running_games")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(stored, 1);

    // a day later nothing can still be playing: the state goes and so does its game
    state.clock.advance_ms(DAY + 1_000);
    let swept = retention::sweep(&state, state.now_ms()).await.unwrap();
    assert_eq!(swept.running_games, 1);
    assert!(!open(ids[0]).await, "the game was closed");
    assert!(store.load_running().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_sweep_closes_an_old_game_whose_state_is_gone_but_not_a_new_one_or_one_with_state() {
    let state = setup().await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    let quiz = post(&router, "/v1/quizzes", &t, quiz_body("q")).await.body;
    let quiz_id: i64 = quiz["id"].as_str().unwrap().parse().unwrap();
    let store = DbStore {
        state: state.clone(),
    };
    let mut open = Vec::new();
    for (room, age) in [
        ("lost", DAY + 1_000),
        ("stored", DAY + 1_000),
        ("new", 1_000),
        ("lost and empty", DAY + 1_000),
    ] {
        let id = quiz_service::ids::new_id();
        store
            .create_game(NewGame {
                id,
                quiz_id,
                session_id: room.into(),
                class_id: "c".into(),
                host_id: "teacher1".into(),
                started_at: state.now_ms() - age,
                mode: 0,
            })
            .await
            .unwrap();
        open.push(id);
    }
    store
        .save_running(RunningRow {
            room: "stored".into(),
            game_id: open[1],
            kind: 0,
            version: 1,
            snapshot: b"{}".to_vec(),
            updated_at: state.now_ms(),
        })
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO players (game_id, user_id, name, joined_at) VALUES (?1, 'u1', 'An', 0)",
    )
    .bind(open[0])
    .execute(&state.pool)
    .await
    .unwrap();

    retention::sweep(&state, state.now_ms()).await.unwrap();

    let ended: Vec<(i64, Option<i64>, Option<i64>)> =
        sqlx::query_as("SELECT id, ended_at, expires_at FROM games ORDER BY started_at")
            .fetch_all(&state.pool)
            .await
            .unwrap();
    let by_id = |id: i64| *ended.iter().find(|g| g.0 == id).unwrap();
    let (_, ended_at, expires_at) = by_id(open[0]);
    near(ended_at.unwrap(), state.now_ms());
    near(expires_at.unwrap(), state.now_ms() + RESULTS_TTL_MS);
    assert_eq!(by_id(open[1]).1, None, "its state is stored: it runs on");
    assert_eq!(by_id(open[2]).1, None, "a new game or lobby is not touched");
    assert!(
        ended.iter().all(|g| g.0 != open[3]),
        "nobody joined it: no result is kept"
    );
}

#[tokio::test]
async fn a_game_ended_without_players_leaves_no_result() {
    let state = setup().await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    let quiz = post(&router, "/v1/quizzes", &t, quiz_body("q")).await.body;
    let quiz_id = quiz["id"].as_str().unwrap();
    let store = DbStore {
        state: state.clone(),
    };
    let played = play_game(&state, &quiz, "teacher1").await;
    let empty = quiz_service::ids::new_id();
    store
        .create_game(NewGame {
            id: empty,
            quiz_id: quiz_id.parse().unwrap(),
            session_id: "s".into(),
            class_id: "c".into(),
            host_id: "teacher1".into(),
            started_at: state.now_ms(),
            mode: 0,
        })
        .await
        .unwrap();
    store
        .write(Batch {
            game_id: empty,
            ended_at: Some(state.now_ms()),
            ..Batch::default()
        })
        .await
        .unwrap();

    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM games")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    assert_eq!(ids, [played], "only the game with players is kept");
}

#[tokio::test]
async fn a_replayed_question_close_does_not_write_its_answers_twice() {
    let state = setup().await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    let quiz = post(&router, "/v1/quizzes", &t, quiz_body("q")).await.body;
    let quiz_id: i64 = quiz["id"].as_str().unwrap().parse().unwrap();
    let question_id: i64 =
        sqlx::query_scalar("SELECT id FROM questions WHERE quiz_id = ?1 LIMIT 1")
            .bind(quiz_id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    let store = DbStore {
        state: state.clone(),
    };
    let game_id = quiz_service::ids::new_id();
    store
        .create_game(NewGame {
            id: game_id,
            quiz_id,
            session_id: "s".into(),
            class_id: "c".into(),
            host_id: "teacher1".into(),
            started_at: state.now_ms(),
            mode: 0,
        })
        .await
        .unwrap();
    // the close of a question, written; then the process died before its snapshot, and the
    // game put back closes the same question again, with answer ids of its own
    let close = |answer_id: i64| Batch {
        game_id,
        players: vec![PlayerWrite {
            id: 7,
            user_id: Some("student1".into()),
            name: "n".into(),
            joined_at: 0,
            score: 1000,
            total_ms: 1,
            correct_count: 1,
            answered: 1,
            best_streak: 1,
        }],
        answers: vec![AnswerWrite {
            id: answer_id,
            player_id: 7,
            question_id,
            selected: vec![1],
            correct: true,
            credit: 1.0,
            points: 1000,
            bonus: 0,
            time_ms: 1,
        }],
        ended_at: None,
    };
    store.write(close(11)).await.unwrap();
    store.write(close(22)).await.unwrap();
    // and a retry of a write that had committed carries the very same ids
    store.write(close(11)).await.unwrap();
    let answers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM answers")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(answers, 1);
}

#[tokio::test]
async fn the_migration_that_makes_answers_unique_first_removes_the_duplicates() {
    let state = setup().await;
    let router = public_router(state.clone());
    let t = ticket(&state, Role::Teacher, "teacher1");
    let quiz = post(&router, "/v1/quizzes", &t, quiz_body("q")).await.body;
    let quiz_id: i64 = quiz["id"].as_str().unwrap().parse().unwrap();
    let question_id: i64 =
        sqlx::query_scalar("SELECT id FROM questions WHERE quiz_id = ?1 LIMIT 1")
            .bind(quiz_id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    sqlx::raw_sql("DROP INDEX idx_answers_player_question; DROP TABLE running_games;")
        .execute(&state.pool)
        .await
        .unwrap();
    let store = DbStore {
        state: state.clone(),
    };
    let game_id = quiz_service::ids::new_id();
    store
        .create_game(NewGame {
            id: game_id,
            quiz_id,
            session_id: "s".into(),
            class_id: "c".into(),
            host_id: "teacher1".into(),
            started_at: state.now_ms(),
            mode: 0,
        })
        .await
        .unwrap();
    store
        .write(Batch {
            game_id,
            players: vec![PlayerWrite {
                id: 7,
                user_id: Some("student1".into()),
                name: "n".into(),
                joined_at: 0,
                score: 0,
                total_ms: 0,
                correct_count: 0,
                answered: 0,
                best_streak: 0,
            }],
            ..Default::default()
        })
        .await
        .unwrap();
    for id in [5, 6, 7] {
        sqlx::query(
            "INSERT INTO answers (id, game_id, player_id, question_id, selected, correct, credit, points, time_ms)
             VALUES (?1, ?2, 7, ?3, '[]', 1, 1.0, 1, 1)",
        )
        .bind(id)
        .bind(game_id)
        .bind(question_id)
        .execute(&state.pool)
        .await
        .unwrap();
    }
    sqlx::raw_sql(include_str!("../migrations/0002_running_games.sql"))
        .execute(&state.pool)
        .await
        .unwrap();
    let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM answers")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    assert_eq!(left, [5], "one answer stays (the lowest id)");
}
