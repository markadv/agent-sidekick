use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::sync::broadcast;

use super::harness::{harness, FakeClient, PromptHook};
use super::{lock, Pool, SendOptions, WatcherLauncher, FINISHED_WATCHES_KEPT};
use crate::agent_client::{BoxFuture, PromptError, PromptOutcome};
use crate::watch::{WatchMsg, WatchState, WatcherLaunch};

type Launches = Arc<Mutex<Vec<WatcherLaunch>>>;
type Feed = Arc<Mutex<Option<broadcast::Receiver<WatchMsg>>>>;

/// A pool whose launcher records each launch; one send warms the lane so the next turn can be scripted.
async fn warm_pool() -> (Pool, Arc<FakeClient>, Launches) {
    let mut h = harness();
    let launches: Launches = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&launches);
    let launcher: WatcherLauncher = Arc::new(move |launch| lock(&sink).push(launch.clone()));
    h.deps.launch_watcher = Some(launcher);
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm up", SendOptions::default()).await;
    let client = lock(&clients).first().cloned().expect("the warm-up spawned a client");
    (pool, client, launches)
}

type Step = Box<dyn Fn(&FakeClient) + Send + Sync>;

/// The next turn subscribes to its watch feed, emits `script`, then returns `outcome`.
fn script_turn(
    pool: &Pool,
    client: &Arc<FakeClient>,
    launches: &Launches,
    script: Vec<Step>,
    outcome: Result<PromptOutcome, String>,
) -> Feed {
    let feed: Feed = Arc::new(Mutex::new(None));
    let hook_feed = Arc::clone(&feed);
    let hook_pool = pool.clone();
    let hook_launches = Arc::clone(launches);
    let hook_client = Arc::clone(client);
    let script = Arc::new(script);
    let hook: PromptHook = Arc::new(move |_, _| {
        let token = lock(&hook_launches).last().map(|launch| launch.token.clone());
        *lock(&hook_feed) = token.and_then(|token| hook_pool.watch(&token)).map(|(_, receiver)| receiver);
        for step in script.iter() {
            step(&hook_client);
        }
        let outcome = outcome.clone();
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { outcome.map_err(|message| PromptError::new(&message)) });
        future
    });
    client.set_prompt_impl(Some(hook));
    feed
}

fn drain(feed: &Feed) -> Vec<WatchMsg> {
    let mut receiver = lock(feed).take().expect("the turn had a watch feed");
    let mut seen = Vec::new();
    while let Ok(message) = receiver.try_recv() {
        seen.push(message);
    }
    seen
}

fn end_turn() -> PromptOutcome {
    PromptOutcome { stop_reason: "end_turn".to_owned(), ..PromptOutcome::default() }
}

fn tool_call(title: &str) -> Box<dyn Fn(&FakeClient) + Send + Sync> {
    let title = title.to_owned();
    Box::new(move |client| {
        client.emit_update(json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "title": title }));
    })
}

fn blocked(entry: &str) -> Box<dyn Fn(&FakeClient) + Send + Sync> {
    let entry = entry.to_owned();
    Box::new(move |client| client.emit_blocked(&entry))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_for_an_owner_with_a_terminal_launches_one_watcher() {
    let (pool, _client, launches) = warm_pool().await;
    pool.set_terminal("local", "t1z");

    pool.send("/repo", "go", SendOptions::default()).await;

    let launches = lock(&launches);
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].terminal, "t1z");
    assert_eq!(launches[0].token, format!("{}-1", std::process::id()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_carries_the_lane_role_number_and_app() {
    let (pool, _client, launches) = warm_pool().await;
    pool.set_terminal("local", "t1z");

    pool.send(
        "/repo",
        "go",
        SendOptions {
            lane: Some("task-a".into()),
            role: Some("executor".into()),
            ..Default::default()
        },
    )
    .await;

    let launches = lock(&launches);
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].name, "pro-task-a-executor-1");
    assert_eq!(launches[0].app.as_deref(), Some("devin"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_for_an_owner_without_a_terminal_launches_nothing() {
    let (pool, _client, launches) = warm_pool().await;

    pool.send("/repo", "go", SendOptions::default()).await;

    assert!(lock(&launches).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_feed_carries_a_tool_call_a_block_and_the_final_done() {
    let (pool, client, launches) = warm_pool().await;
    pool.set_terminal("local", "t1z");
    let feed = script_turn(
        &pool,
        &client,
        &launches,
        vec![tool_call("Read a.rs"), blocked("shell: rm x"), tool_call("Edit a.rs")],
        Ok(end_turn()),
    );

    pool.send("/repo", "go", SendOptions::default()).await;

    assert_eq!(
        drain(&feed),
        vec![
            WatchMsg::Line("tool: Read a.rs".to_owned()),
            WatchMsg::Line("blocked: shell: rm x".to_owned()),
            WatchMsg::State(WatchState::Blocked),
            WatchMsg::Line("tool: Edit a.rs".to_owned()),
            WatchMsg::State(WatchState::Working),
            WatchMsg::State(WatchState::Done),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_turn_ends_the_feed_with_error() {
    let (pool, client, launches) = warm_pool().await;
    pool.set_terminal("local", "t1z");
    let feed = script_turn(&pool, &client, &launches, vec![], Err("agent crashed".to_owned()));

    pool.send("/repo", "go", SendOptions::default()).await;

    assert_eq!(drain(&feed), vec![WatchMsg::State(WatchState::Error)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finished_turns_token_answers_its_final_state() {
    let (pool, _client, launches) = warm_pool().await;
    pool.set_terminal("local", "t1z");

    pool.send("/repo", "go", SendOptions::default()).await;

    let token = lock(&launches).last().expect("one launch").token.clone();
    let (state, _receiver) = pool.watch(&token).expect("a settled run keeps its final state");
    assert_eq!(state, WatchState::Done);
    assert!(pool.watch("0-0").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_the_terminal_stops_later_launches() {
    let (pool, _client, launches) = warm_pool().await;
    pool.set_terminal("local", "t1z");
    pool.clear_terminal("local");

    pool.send("/repo", "go", SendOptions::default()).await;

    assert!(lock(&launches).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_settled_more_than_the_kept_count_ago_is_forgotten() {
    let (pool, _client, launches) = warm_pool().await;
    pool.set_terminal("local", "t1z");

    for _ in 0..=FINISHED_WATCHES_KEPT {
        pool.send("/repo", "go", SendOptions::default()).await;
    }

    let tokens: Vec<String> = lock(&launches).iter().map(|launch| launch.token.clone()).collect();
    assert_eq!(tokens.len(), FINISHED_WATCHES_KEPT + 1);
    assert!(pool.watch(&tokens[0]).is_none());
    assert!(matches!(pool.watch(&tokens[1]), Some((WatchState::Done, _))));
}
