//! Sign-of-life retries of applications whose track failed transiently.

use std::sync::Arc;

use stache_macos::DisplayLayout;
use stache_macos::applications::LifecycleKind;
use stache_macos::ax::AxError;
use stache_macos::windows::{
    ApplicationChange, EnumerationAbort, TrackOutcome, WindowChange, WindowEventKind,
};

use super::*;
use crate::test_support::{Feed, app, display, info, one_display, run, step};

/// App 1 (Editor) answered its track with `outcome`; app 2 (Other) is healthy.
fn failed_with(outcome: TrackOutcome) -> (TilingState, Feed) {
    let mut feed = Feed::new(1);
    let (state, _) = run(TilingState::new("com.stache.app"), vec![
        Input::Displays(Arc::new(one_display())),
        Input::Start(feed.stamp),
        Input::Applications {
            stamp: feed.stamp,
            apps: vec![
                info(1, "com.editor", "Editor"),
                info(2, "com.other", "Other"),
            ],
        },
        track(&feed, 1, outcome),
        track(&feed, 2, TrackOutcome::Tracking),
    ]);
    let (state, _) = step(state, feed.complete(app(2)));
    (state, feed)
}

/// App 1 failed with `CannotComplete` (the live Zed case).
fn failed() -> (TilingState, Feed) {
    let (state, feed) = failed_with(TrackOutcome::Failed(AxError::CannotComplete));
    assert!(state.startup.failed.contains(&app(1)));
    (state, feed)
}

fn track(feed: &Feed, n: u64, outcome: TrackOutcome) -> Input {
    Input::Completion {
        stamp: feed.stamp,
        result: CompletionResult::Track(app(n), outcome),
    }
}

fn notice(kind: LifecycleKind, n: u64) -> Input {
    Input::Lifecycle {
        kind,
        info: AppInfo {
            application: app(n),
            pid: i32::try_from(n).expect("pid"),
            bundle_id: String::new(),
            name: String::new(),
        },
    }
}

fn two_displays() -> DisplayLayout {
    DisplayLayout::new(vec![
        display(1, true, Some(60.0), 0.0),
        display(2, false, Some(60.0), 1920.0),
    ])
}

/// Track and refresh requests for application `n`.
fn retries(effects: &[Effect], n: u64) -> usize {
    effects
        .iter()
        .filter(|e| {
            matches!(e, Effect::Track { application, .. } | Effect::Refresh { application, .. }
                if *application == app(n))
        })
        .count()
}

/// Spends the time-based retries the actor would issue, each failing again.
fn spend_timed_retries(mut state: TilingState, feed: &Feed) -> TilingState {
    for _ in 0..5 {
        let (next, effects) = step(state, Input::RetryTrack(app(1)));
        assert_eq!(retries(&effects, 1), 1);
        let (next, _) = step(
            next,
            track(feed, 1, TrackOutcome::Failed(AxError::CannotComplete)),
        );
        state = next;
    }
    state
}

#[test]
fn an_unhidden_notice_retries_a_failed_app_past_its_timed_retries_and_it_recovers() {
    let (state, mut feed) = failed();
    let mut state = spend_timed_retries(state, &feed);
    state.take_revived();
    let (mut state, effects) = step(state, notice(LifecycleKind::Unhidden, 1));
    assert_eq!(retries(&effects, 1), 1);
    assert_eq!(state.take_revived(), vec![(app(1), LifeSign::Unhidden)]);
    let (state, _) = run(state, vec![
        track(&feed, 1, TrackOutcome::Tracking),
        feed.complete(app(1)),
    ]);
    assert!(state.snapshot().failed_apps.is_empty());
    assert!(state.startup.transient.is_empty());
    assert_eq!(state.phase(), Phase::Complete);
}

#[test]
fn a_hidden_notice_retries_a_failed_app() {
    let (state, _feed) = failed();
    let (mut state, effects) = step(state, notice(LifecycleKind::Hidden, 1));
    assert_eq!(retries(&effects, 1), 1);
    assert_eq!(state.take_revived(), vec![(app(1), LifeSign::Hidden)]);
}

#[test]
fn a_real_display_change_retries_a_failed_app_and_a_repeated_layout_does_not() {
    let (state, _feed) = failed();
    let (state, effects) = step(state, Input::Displays(Arc::new(one_display())));
    assert_eq!(retries(&effects, 1), 0, "the same layout is no change");
    let (mut state, effects) = step(state, Input::Displays(Arc::new(two_displays())));
    assert_eq!(retries(&effects, 1), 1);
    assert_eq!(state.take_revived(), vec![(app(1), LifeSign::DisplayChange)]);
}

/// App 1 tracks (its observer is registered) but its listing aborts.
fn aborted(reason: EnumerationAbort) -> (TilingState, Feed) {
    let (state, mut feed) = failed_with(TrackOutcome::Tracking);
    let (state, _) = step(
        state,
        feed.input(WindowEventKind::EnumerationAborted { application: app(1), reason }),
    );
    assert!(state.startup.failed.contains(&app(1)));
    (state, feed)
}

#[test]
fn an_accessibility_notification_retries_an_app_whose_listing_aborted() {
    let (state, mut feed) = aborted(EnumerationAbort::Failed(AxError::CannotComplete));
    let (mut state, effects) = step(
        state,
        feed.input(WindowEventKind::Application {
            application: app(1),
            change: ApplicationChange::Shown,
        }),
    );
    assert_eq!(retries(&effects, 1), 1, "the tracked app is listed again");
    assert_eq!(state.take_revived(), vec![(app(1), LifeSign::Accessibility)]);
    let (state, _) = step(state, feed.complete(app(1)));
    assert!(state.snapshot().failed_apps.is_empty());
    // A window notification of a still-failed app retries it too.
    let (state, mut feed) = aborted(EnumerationAbort::DeadlineExceeded);
    let window = feed.token(1, 9);
    let (_, effects) = step(state, feed.change(window, WindowChange::TitleChanged));
    assert_eq!(retries(&effects, 1), 1);
}

#[test]
fn listing_results_are_not_signs_of_life() {
    let (state, mut feed) = aborted(EnumerationAbort::Failed(AxError::CannotComplete));
    let window = feed.token(1, 9);
    let (state, effects) = run(state, vec![
        feed.enumerated(window, "listed", 9),
        feed.change(window, WindowChange::Suspended),
    ]);
    assert_eq!(retries(&effects, 1), 0);
    assert!(state.startup.revived.is_empty());
}

#[test]
fn a_burst_of_signs_while_a_retry_is_in_flight_issues_one_retry() {
    let (state, mut feed) = aborted(EnumerationAbort::Failed(AxError::CannotComplete));
    let window = feed.token(1, 9);
    let (mut state, effects) = run(state, vec![
        notice(LifecycleKind::Unhidden, 1),
        feed.change(window, WindowChange::Moved),
        notice(LifecycleKind::Hidden, 1),
        notice(LifecycleKind::Unhidden, 1),
    ]);
    assert_eq!(retries(&effects, 1), 1);
    assert_eq!(state.take_revived().len(), 1);
    // The retry failed again: the next sign is one more attempt.
    let (state, _) = step(
        state,
        feed.input(WindowEventKind::EnumerationAborted {
            application: app(1),
            reason: EnumerationAbort::Failed(AxError::CannotComplete),
        }),
    );
    let (_, effects) = step(state, notice(LifecycleKind::Unhidden, 1));
    assert_eq!(retries(&effects, 1), 1);

    // The same for an untracked app: one track while it is awaited.
    let (state, _feed) = failed();
    let (_, effects) = run(state, vec![
        notice(LifecycleKind::Unhidden, 1),
        notice(LifecycleKind::Hidden, 1),
        Input::Displays(Arc::new(two_displays())),
        notice(LifecycleKind::Unhidden, 1),
    ]);
    assert_eq!(retries(&effects, 1), 1);
}

#[test]
fn a_sign_of_a_healthy_app_issues_nothing() {
    let (state, mut feed) = failed();
    let window = feed.token(2, 1);
    let (mut state, effects) = run(state, vec![
        notice(LifecycleKind::Unhidden, 2),
        notice(LifecycleKind::Hidden, 2),
        feed.change(window, WindowChange::Moved),
    ]);
    assert_eq!(retries(&effects, 2), 0);
    assert_eq!(retries(&effects, 1), 0);
    assert!(state.take_revived().is_empty());
}

#[test]
fn a_non_recoverable_failure_is_not_retried_on_signs() {
    let (state, mut feed) = aborted(EnumerationAbort::Failed(AxError::ApiDisabled));
    let window = feed.token(1, 9);
    let (state, effects) = run(state, vec![
        notice(LifecycleKind::Unhidden, 1),
        feed.change(window, WindowChange::Moved),
        Input::Displays(Arc::new(two_displays())),
    ]);
    // The display change lists every tracked application, this one included,
    // as before; no sign-of-life retry is added.
    assert!(state.startup.revived.is_empty());
    assert_eq!(retries(&effects, 1), 1, "only the display change's listing");

    let (state, _feed) = failed_with(TrackOutcome::PermissionDenied);
    assert!(state.startup.failed.contains(&app(1)));
    let (mut state, effects) = run(state, vec![
        notice(LifecycleKind::Unhidden, 1),
        Input::Displays(Arc::new(two_displays())),
    ]);
    assert_eq!(retries(&effects, 1), 0);
    assert!(state.take_revived().is_empty());
}

/// The live case: the activation retry ran while the application was still
/// unresponsive (hidden, its accessibility timing out) and failed again; the
/// unhide that followed is the sign of life that tracks it.
#[test]
fn an_activation_retry_that_fails_again_is_followed_by_the_next_sign_of_life() {
    let (state, feed) = failed();
    let state = spend_timed_retries(state, &feed);
    let (state, effects) = step(state, Input::Activated(app(1)));
    assert_eq!(retries(&effects, 1), 1, "the activation retries");
    assert_eq!(state.startup.retries.get(&app(1)), Some(&1));
    let (state, _) = step(
        state,
        track(&feed, 1, TrackOutcome::Failed(AxError::CannotComplete)),
    );
    assert!(state.startup.failed.contains(&app(1)) && state.startup.transient.contains(&app(1)));
    let (mut state, effects) = step(state, notice(LifecycleKind::Unhidden, 1));
    assert_eq!(retries(&effects, 1), 1);
    assert_eq!(
        state.startup.retries.get(&app(1)),
        Some(&1),
        "a sign of life spends no activation retry"
    );
    assert_eq!(state.take_revived(), vec![(app(1), LifeSign::Unhidden)]);
}
