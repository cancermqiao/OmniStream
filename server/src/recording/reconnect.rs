use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

use crate::{
    checker::STREAMLINK_PATH,
    platform::{LivePlatform, detect_platform},
};

#[derive(Default)]
pub(super) struct ReconnectPolicy {
    enabled: bool,
    qualities: Vec<String>,
    selected: usize,
    short_exits: u32,
}

impl ReconnectPolicy {
    pub(super) async fn new(url: &str, quality: &str) -> Self {
        if detect_platform(url) != LivePlatform::Huya {
            return Self::default();
        }
        let mut command = Command::new(STREAMLINK_PATH);
        command.args(["--json", url]).kill_on_drop(true);
        let qualities = match tokio::time::timeout(Duration::from_secs(20), command.output()).await
        {
            Ok(Ok(output)) if output.status.success() => {
                serde_json::from_slice::<Value>(&output.stdout)
                    .ok()
                    .map(|body| same_quality_lines(&body, quality))
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        Self { enabled: true, qualities, ..Self::default() }
    }

    pub(super) fn quality(&self) -> Option<&str> {
        self.qualities.get(self.selected).map(String::as_str)
    }

    pub(super) fn after_exit(&mut self, elapsed: Duration, expected_split: bool) -> Duration {
        if !self.enabled {
            return Duration::from_secs(5);
        }
        if expected_split {
            self.short_exits = 0;
            return Duration::from_secs(5);
        }
        if elapsed >= Duration::from_secs(300) {
            self.short_exits = 0;
            if self.qualities.len() > 1 {
                self.selected = (self.selected + 1) % self.qualities.len();
                return Duration::from_secs(1);
            }
            return Duration::from_secs(5);
        }
        self.short_exits = self.short_exits.saturating_add(1);
        if !self.qualities.is_empty() {
            self.selected = (self.selected + 1) % self.qualities.len();
        }
        let lines = self.qualities.len().max(1) as u32;
        if lines > 1 && !self.short_exits.is_multiple_of(lines) {
            return Duration::from_secs(1);
        }
        let rounds = (self.short_exits / lines).max(1);
        Duration::from_secs((5 * 2u64.pow(rounds.saturating_sub(1).min(4))).min(60))
    }
}

fn same_quality_lines(body: &Value, requested: &str) -> Vec<String> {
    let Some(streams) = body.get("streams").and_then(Value::as_object) else {
        return Vec::new();
    };
    let named = streams
        .keys()
        .filter(|key| key.starts_with("hs_") || key.starts_with("tx_") || key.starts_with("al_"))
        .collect::<Vec<_>>();
    let selected = streams
        .get(requested)
        .and_then(|alias| {
            named.iter().find(|key| streams.get(key.as_str()) == Some(alias)).copied()
        })
        .or_else(|| named.iter().find(|key| key.as_str() == requested).copied());
    let rank = |key: &str| {
        key.split_once('_')
            .map(|(_, suffix)| {
                if suffix == "source" {
                    u64::MAX
                } else {
                    suffix.trim_end_matches('k').parse::<u64>().unwrap_or(0)
                }
            })
            .unwrap_or(0)
    };
    let target = selected.map(|key| rank(key)).or_else(|| match requested {
        "best" => named.iter().map(|key| rank(key)).max(),
        "worst" => named.iter().map(|key| rank(key)).min(),
        _ => None,
    });
    let Some(target) = target else {
        return Vec::new();
    };
    let mut lines =
        named.into_iter().filter(|key| rank(key) == target).cloned().collect::<Vec<_>>();
    lines.sort_by_key(|key| {
        (Some(key.as_str()) != selected.map(String::as_str), !key.starts_with("tx_"), key.clone())
    });
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_preserves_selected_quality_and_rotates_cdns() {
        let body = serde_json::json!({"streams": {
            "best": {"url":"hs"}, "hs_source":{"url":"hs"},
            "tx_source":{"url":"tx"}, "al_source":{"url":"al"},
            "hs_4000k":{"url":"lower"}
        }});
        let mut policy = ReconnectPolicy {
            enabled: true,
            qualities: same_quality_lines(&body, "best"),
            ..Default::default()
        };
        assert_eq!(policy.quality(), Some("hs_source"));
        assert_eq!(policy.after_exit(Duration::from_secs(60), false), Duration::from_secs(1));
        assert_eq!(policy.quality(), Some("tx_source"));
        assert_eq!(policy.after_exit(Duration::from_secs(60), false), Duration::from_secs(1));
        assert_eq!(policy.quality(), Some("al_source"));
        assert_eq!(policy.after_exit(Duration::from_secs(60), false), Duration::from_secs(5));
        assert_eq!(policy.quality(), Some("hs_source"));
    }

    #[test]
    fn repeated_short_exits_back_off_and_stable_segments_reset() {
        let mut policy = ReconnectPolicy { enabled: true, ..Default::default() };
        let delays = (0..6)
            .map(|_| policy.after_exit(Duration::from_secs(30), false).as_secs())
            .collect::<Vec<_>>();
        assert_eq!(delays, [5, 10, 20, 40, 60, 60]);
        policy.after_exit(Duration::from_secs(300), false);
        assert_eq!(policy.after_exit(Duration::from_secs(30), false).as_secs(), 5);
        policy.after_exit(Duration::from_secs(30), true);
        assert_eq!(policy.short_exits, 0);
    }

    #[test]
    fn explicit_quality_does_not_fall_back_to_source_or_lower_bitrate() {
        let body =
            serde_json::json!({"streams": {"hs_4000k":1,"tx_4000k":2,"al_2000k":3,"tx_source":4}});
        assert_eq!(same_quality_lines(&body, "hs_4000k"), ["hs_4000k", "tx_4000k"]);
        assert!(same_quality_lines(&body, "missing").is_empty());
    }

    #[test]
    fn stable_unexpected_exit_switches_line_but_normal_split_keeps_it() {
        let mut policy = ReconnectPolicy {
            enabled: true,
            qualities: vec!["hs_source".into(), "tx_source".into()],
            ..Default::default()
        };
        assert_eq!(policy.after_exit(Duration::from_secs(600), false).as_secs(), 1);
        assert_eq!(policy.quality(), Some("tx_source"));
        policy.after_exit(Duration::from_secs(7200), true);
        assert_eq!(policy.quality(), Some("tx_source"));
    }
}
