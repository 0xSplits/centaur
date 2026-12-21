//! Keeps Codex working when a provider runs out of usage.
//!
//! A provider billed through a subscription (a ChatGPT login, say) refuses
//! requests once its usage window is spent, and keeps refusing until the
//! window resets. With a fallback provider configured, a turn that hits that
//! limit moves to the fallback instead of failing, later turns stay there, and
//! the conversation returns to its own provider once the limit has had time to
//! lift.
//!
//! This module decides which [`Route`] a turn runs on, recognizes Codex's
//! usage-limit failure, and holds the prompt that hands a turn to the
//! fallback. Withholding the failure and moving the conversation between
//! providers is the caller's job.

use std::time::{Duration, Instant};

use serde_json::Value;

use crate::protocol::UserInput;
use crate::sandbox_context::non_empty_env;

/// How long a provider is left alone after reporting its usage limit when
/// `CODEX_USAGE_LIMIT_RETRY_AFTER_SECS` is unset. Trying again early costs one
/// refused request and a move there and back, so this favors getting back to
/// the cheaper provider.
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(30 * 60);

/// What the fallback provider is told when it takes over a turn. The
/// conversation it inherits already holds the user's message and whatever the
/// turn got done, so it is asked to carry on, not sent the message again.
pub(super) const CONTINUE_PROMPT: &str = "[Automated note from the system, not written by the \
user] Your work on the user's last message was interrupted before you finished. Carry on from \
where it stopped: complete what that message asked for, using the tool results and progress \
already in this conversation instead of redoing them. The user has already seen anything you \
wrote before the interruption, so do not repeat it. Do not mention the interruption or this note \
in your reply.";

/// A model and the provider that serves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Route {
    /// `None` leaves the choice to the provider's configured default.
    pub(super) model: Option<String>,
    pub(super) provider: String,
}

/// The route a usage limit pushed the conversation off, and when to try it
/// again.
#[derive(Debug)]
struct Limited {
    route: Route,
    /// `None` when the configured delay is too long to ever come due.
    retry_at: Option<Instant>,
}

/// Usage-limit routing for one harness process, which serves one conversation.
#[derive(Debug)]
pub(super) struct UsageLimitFallback {
    /// Where turns go while their own provider is out of usage. `None` turns
    /// the fallback off: a usage limit then fails the turn.
    fallback: Option<Route>,
    /// How long a provider is left alone after it reports its usage limit.
    retry_after: Duration,
    /// Set while a usage limit keeps the conversation off its own route.
    limited: Option<Limited>,
}

impl UsageLimitFallback {
    /// Reads `CODEX_USAGE_LIMIT_FALLBACK_PROVIDER`, the optional
    /// `CODEX_USAGE_LIMIT_FALLBACK_MODEL`, and
    /// `CODEX_USAGE_LIMIT_RETRY_AFTER_SECS`.
    pub(super) fn from_env() -> Self {
        let fallback = non_empty_env("CODEX_USAGE_LIMIT_FALLBACK_PROVIDER").map(|provider| Route {
            model: non_empty_env("CODEX_USAGE_LIMIT_FALLBACK_MODEL"),
            provider,
        });
        let retry_after = non_empty_env("CODEX_USAGE_LIMIT_RETRY_AFTER_SECS")
            .and_then(|secs| secs.parse().ok())
            .map_or(DEFAULT_RETRY_AFTER, Duration::from_secs);
        Self::new(fallback, retry_after)
    }

    fn new(fallback: Option<Route>, retry_after: Duration) -> Self {
        Self {
            fallback,
            retry_after,
            limited: None,
        }
    }

    /// The conversation's own route while a usage limit keeps it off that
    /// route. The caller resolves the next turn against this instead of
    /// against the fallback the thread sits on.
    pub(super) fn limited_route(&self) -> Option<&Route> {
        self.limited.as_ref().map(|limited| &limited.route)
    }

    /// The route a turn runs on, given the route the caller `resolved` for it.
    pub(super) fn route_turn(&mut self, resolved: Route, now: Instant) -> Route {
        let Some(limited) = &mut self.limited else {
            return resolved;
        };
        if resolved.provider != limited.route.provider {
            // The turn chose a provider that is not known to be limited, so
            // the conversation now belongs there.
            self.limited = None;
            return resolved;
        }
        limited.route = resolved.clone();
        if limited.retry_at.is_some_and(|retry_at| now >= retry_at) {
            // Limited long enough ago to be worth another try. Until a turn
            // starts there the record stays, with its next retry a full delay
            // away, in case the conversation cannot be moved back.
            limited.retry_at = now.checked_add(self.retry_after);
            return resolved;
        }
        self.fallback_for(&resolved).unwrap_or(resolved)
    }

    /// Whether a turn on `provider` has somewhere to go if the provider
    /// reports its usage limit.
    pub(super) fn has_fallback_for(&self, provider: &str) -> bool {
        self.fallback
            .as_ref()
            .is_some_and(|fallback| fallback.provider != provider)
    }

    /// Records that the provider of `limited` reported its usage limit, and
    /// returns the route to finish the turn on. `None` means the turn has
    /// nowhere to go: no fallback is configured, or the fallback itself is the
    /// provider out of usage.
    pub(super) fn on_usage_limit(&mut self, limited: &Route, now: Instant) -> Option<Route> {
        let fallback = self.fallback_for(limited)?;
        self.limited = Some(Limited {
            route: limited.clone(),
            retry_at: now.checked_add(self.retry_after),
        });
        Some(fallback)
    }

    /// Records that a turn is starting on `provider`. If that provider is the
    /// limited one, the conversation is back on its own route and needs no
    /// more routing around it; whether the limit still stands is for this turn
    /// to find out.
    pub(super) fn turn_starting_on(&mut self, provider: &str) {
        self.limited
            .take_if(|limited| limited.route.provider == provider);
    }

    /// The fallback route for a turn that wanted `route`, keeping the turn's
    /// model when the fallback names none.
    fn fallback_for(&self, route: &Route) -> Option<Route> {
        let fallback = self.fallback.as_ref()?;
        (fallback.provider != route.provider).then(|| Route {
            model: fallback.model.clone().or_else(|| route.model.clone()),
            provider: fallback.provider.clone(),
        })
    }
}

/// The `codexErrorInfo` values Codex itself counts as a usage limit: a spent
/// plan allowance or quota, and the API spend caps.
const USAGE_LIMIT_ERRORS: [&str; 4] = [
    "usageLimitExceeded",
    "apiKeySpendLimitExceeded",
    "projectSpendLimitExceeded",
    "organizationSpendLimitExceeded",
];

/// True for the notification that ends a turn because the provider's usage
/// limit is spent. Codex reports it on the turn's `error` notification and on
/// the failed `turn/completed` that follows. Ordinary rate limiting is a
/// different error and is not matched.
pub(super) fn is_usage_limit_error(notification: &Value) -> bool {
    notification
        .pointer("/params/error/codexErrorInfo")
        .or_else(|| notification.pointer("/params/turn/error/codexErrorInfo"))
        .and_then(Value::as_str)
        .is_some_and(|info| USAGE_LIMIT_ERRORS.contains(&info))
}

/// The input that has the fallback provider finish the turn that `original`
/// started. The text of `original` reaches the fallback with the rest of the
/// conversation; its images and other attachments cannot, so they are sent
/// again here.
pub(super) fn continue_input(original: &[UserInput]) -> Vec<UserInput> {
    let prompt = UserInput::Text {
        text: CONTINUE_PROMPT.to_owned(),
        text_elements: Vec::new(),
    };
    let attachments = original
        .iter()
        .filter(|input| !matches!(input, UserInput::Text { .. }))
        .cloned();
    std::iter::once(prompt).chain(attachments).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const RETRY_AFTER: Duration = Duration::from_secs(60);

    fn on(provider: &str, model: &str) -> Route {
        Route {
            model: Some(model.to_owned()),
            provider: provider.to_owned(),
        }
    }

    fn subscription() -> Route {
        on("subscription", "plan-model")
    }

    fn metered() -> Route {
        on("metered", "metered-model")
    }

    fn fallback_to_metered() -> UsageLimitFallback {
        UsageLimitFallback::new(Some(metered()), RETRY_AFTER)
    }

    /// A fallback that has just moved a `subscription()` turn to `metered()`.
    fn limited_at(now: Instant) -> UsageLimitFallback {
        let mut fallback = fallback_to_metered();
        assert_eq!(
            fallback.on_usage_limit(&subscription(), now),
            Some(metered())
        );
        fallback
    }

    #[test]
    fn turns_run_where_they_resolve_until_a_limit_is_hit() {
        let mut fallback = fallback_to_metered();
        assert_eq!(fallback.limited_route(), None);
        assert_eq!(
            fallback.route_turn(subscription(), Instant::now()),
            subscription()
        );
    }

    #[test]
    fn only_a_provider_other_than_the_fallback_has_a_fallback() {
        let fallback = fallback_to_metered();
        assert!(fallback.has_fallback_for("subscription"));
        assert!(!fallback.has_fallback_for("metered"));
        assert!(!UsageLimitFallback::new(None, RETRY_AFTER).has_fallback_for("subscription"));
    }

    #[test]
    fn without_a_fallback_a_usage_limit_has_nowhere_to_go() {
        let mut fallback = UsageLimitFallback::new(None, RETRY_AFTER);
        assert_eq!(
            fallback.on_usage_limit(&subscription(), Instant::now()),
            None
        );
        assert_eq!(fallback.limited_route(), None);
    }

    #[test]
    fn a_limit_on_the_fallback_provider_itself_is_not_rerouted() {
        let mut fallback = fallback_to_metered();
        assert_eq!(fallback.on_usage_limit(&metered(), Instant::now()), None);
        assert_eq!(fallback.limited_route(), None);
    }

    #[test]
    fn the_fallback_keeps_the_turns_model_when_it_names_none() {
        let any_model = Route {
            model: None,
            provider: "metered".to_owned(),
        };
        let mut fallback = UsageLimitFallback::new(Some(any_model), RETRY_AFTER);
        assert_eq!(
            fallback.on_usage_limit(&subscription(), Instant::now()),
            Some(on("metered", "plan-model"))
        );
    }

    #[test]
    fn a_limited_conversation_runs_on_the_fallback_but_keeps_its_own_route() {
        let start = Instant::now();
        let mut fallback = limited_at(start);
        // The caller resolves against this, not against the fallback.
        assert_eq!(fallback.limited_route(), Some(&subscription()));
        let before_retry = start + RETRY_AFTER - Duration::from_secs(1);
        assert_eq!(fallback.route_turn(subscription(), before_retry), metered());
        assert_eq!(fallback.limited_route(), Some(&subscription()));
    }

    #[test]
    fn a_turn_that_changes_model_on_the_limited_provider_changes_the_route_to_return_to() {
        let start = Instant::now();
        let mut fallback = limited_at(start);
        let other_model = on("subscription", "other-plan-model");
        assert_eq!(fallback.route_turn(other_model.clone(), start), metered());
        assert_eq!(fallback.limited_route(), Some(&other_model));
    }

    #[test]
    fn the_limited_provider_is_tried_again_once_the_retry_delay_has_passed() {
        let start = Instant::now();
        let mut fallback = limited_at(start);
        let retry = start + RETRY_AFTER;
        assert_eq!(fallback.route_turn(subscription(), retry), subscription());
        assert_eq!(fallback.limited_route(), Some(&subscription()));
    }

    #[test]
    fn a_retry_that_never_reached_the_provider_is_made_again_a_full_delay_later() {
        // The move back can fail before any turn runs. The conversation must
        // not be stranded on the fallback, nor retry on every turn.
        let start = Instant::now();
        let mut fallback = limited_at(start);
        let retry = start + RETRY_AFTER;
        assert_eq!(fallback.route_turn(subscription(), retry), subscription());
        assert_eq!(fallback.route_turn(subscription(), retry), metered());
        assert_eq!(
            fallback.route_turn(subscription(), retry + RETRY_AFTER),
            subscription()
        );
    }

    #[test]
    fn a_turn_starting_on_the_limited_provider_ends_the_limit_record() {
        let start = Instant::now();
        let mut fallback = limited_at(start);
        fallback.route_turn(subscription(), start + RETRY_AFTER);
        fallback.turn_starting_on("subscription");
        assert_eq!(fallback.limited_route(), None);
    }

    #[test]
    fn a_turn_starting_on_the_fallback_does_not_end_the_limit_record() {
        let start = Instant::now();
        let mut fallback = limited_at(start);
        fallback.turn_starting_on("metered");
        assert_eq!(fallback.limited_route(), Some(&subscription()));
    }

    #[test]
    fn a_retry_that_hits_the_limit_again_pushes_the_next_retry_out() {
        let start = Instant::now();
        let mut fallback = limited_at(start);
        let retry = start + RETRY_AFTER;
        assert_eq!(fallback.route_turn(subscription(), retry), subscription());
        assert_eq!(
            fallback.on_usage_limit(&subscription(), retry),
            Some(metered())
        );
        assert_eq!(fallback.route_turn(subscription(), retry), metered());
        assert_eq!(
            fallback.route_turn(subscription(), retry + RETRY_AFTER),
            subscription()
        );
    }

    #[test]
    fn a_turn_that_chooses_another_provider_ends_the_limit_record() {
        let start = Instant::now();
        let mut fallback = limited_at(start);
        let elsewhere = on("third", "third-model");
        assert_eq!(fallback.route_turn(elsewhere.clone(), start), elsewhere);
        assert_eq!(fallback.limited_route(), None);
    }

    #[test]
    fn a_retry_delay_too_long_to_represent_never_comes_due() {
        let start = Instant::now();
        let mut fallback = UsageLimitFallback::new(Some(metered()), Duration::MAX);
        assert_eq!(
            fallback.on_usage_limit(&subscription(), start),
            Some(metered())
        );
        assert_eq!(
            fallback.route_turn(subscription(), start + RETRY_AFTER),
            metered()
        );
    }

    #[test]
    fn the_continue_input_resends_attachments_but_not_text() {
        let image = UserInput::Image {
            detail: None,
            url: "data:image/png;base64,AAAA".to_owned(),
        };
        let original = [
            UserInput::Text {
                text: "what is this?".to_owned(),
                text_elements: Vec::new(),
            },
            image.clone(),
        ];
        let prompt = UserInput::Text {
            text: CONTINUE_PROMPT.to_owned(),
            text_elements: Vec::new(),
        };
        assert_eq!(continue_input(&original), [prompt, image]);
    }

    #[test]
    fn recognizes_the_usage_limit_on_either_terminal_notification() {
        let error = json!({
            "message": "You've hit your usage limit.",
            "codexErrorInfo": "usageLimitExceeded",
            "additionalDetails": null
        });
        assert!(is_usage_limit_error(&json!({
            "method": "error",
            "params": { "error": error, "willRetry": false }
        })));
        assert!(is_usage_limit_error(&json!({
            "method": "turn/completed",
            "params": { "turn": { "id": "turn-1", "status": "failed", "error": error } }
        })));
    }

    #[test]
    fn recognizes_the_api_spend_caps() {
        for info in [
            "apiKeySpendLimitExceeded",
            "projectSpendLimitExceeded",
            "organizationSpendLimitExceeded",
        ] {
            let error =
                json!({ "method": "error", "params": { "error": { "codexErrorInfo": info } } });
            assert!(is_usage_limit_error(&error), "{info}");
        }
    }

    #[test]
    fn other_failures_are_not_usage_limits() {
        for info in [
            json!("other"),
            json!("rateLimitExceeded"),
            json!(null),
            json!({ "responseTooManyFailedAttempts": { "httpStatusCode": 429 } }),
        ] {
            let error =
                json!({ "method": "error", "params": { "error": { "codexErrorInfo": info } } });
            assert!(!is_usage_limit_error(&error), "{error}");
        }
        assert!(!is_usage_limit_error(&json!({
            "method": "error",
            "params": { "error": { "message": "usage limit" } }
        })));
        assert!(!is_usage_limit_error(&json!({
            "method": "turn/completed",
            "params": { "turn": { "status": "completed", "error": null } }
        })));
    }
}
