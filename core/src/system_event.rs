//! One-line descriptions of system events, from a message's `eventDetail`:
//! "Robin added Megan", "Call ended · 12 min".

use serde_json::Value;

/// Describe a system event. `me` is your user ID; `name_of` looks up a
/// user's name when the event doesn't carry it. `None` if `detail` isn't
/// JSON.
pub fn describe(
    detail: &str,
    me: Option<&str>,
    name_of: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let detail: Value = serde_json::from_str(detail).ok()?;
    let names = Names {
        me,
        name_of: &name_of,
    };
    let kind = detail
        .get("@odata.type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_start_matches("#microsoft.graph.")
        .trim_end_matches("EventMessageDetail");
    let who = names.initiator(&detail);
    let members = || names.list(detail.get("members"));
    let text = match kind {
        "membersAdded" => format!("{who} added {}", members()),
        "membersDeleted" => {
            let removed = members();
            if removed == who || (who == "You" && removed == "you") {
                format!("{who} left")
            } else {
                format!("{who} removed {removed}")
            }
        }
        "membersJoined" => format!("{} joined", capitalize(&members())),
        "membersLeft" => format!("{} left", capitalize(&members())),
        "chatRenamed" => match detail.get("chatDisplayName").and_then(Value::as_str) {
            Some(name) if !name.is_empty() => format!("{who} renamed the chat to “{name}”"),
            _ => format!("{who} removed the chat name"),
        },
        "callStarted" => match call_kind(&detail) {
            "meeting" => format!("{who} started a meeting"),
            "screenShare" => format!("{who} started sharing their screen"),
            _ => format!("{who} started a call"),
        },
        "callEnded" => {
            let what = match call_kind(&detail) {
                "meeting" => "Meeting ended",
                "screenShare" => "Screen sharing ended",
                _ => "Call ended",
            };
            match detail
                .get("callDuration")
                .and_then(Value::as_str)
                .and_then(duration)
            {
                Some(d) => format!("{what} · {d}"),
                None => what.to_owned(),
            }
        }
        "callRecording" => "Call recorded".to_owned(),
        "callTranscript" => "Call transcript available".to_owned(),
        "messagePinned" => format!("{who} pinned a message"),
        "messageUnpinned" => format!("{who} unpinned a message"),
        "teamsAppInstalled" => format!("{who} added {}", app_name(&detail)),
        "teamsAppRemoved" => format!("{who} removed {}", app_name(&detail)),
        "teamsAppUpgraded" => format!("{who} updated {}", app_name(&detail)),
        "tabUpdated" => format!("{who} changed a tab"),
        "meetingPolicyUpdated" => "Meeting settings changed".to_owned(),
        "conversationMemberRoleUpdated" => {
            let member = detail
                .pointer("/conversationMemberUser/id")
                .and_then(Value::as_str)
                .map(|id| names.of(id, None))
                .unwrap_or_else(|| "a member".to_owned());
            format!("{who} changed the role of {member}")
        }
        "" => "System event".to_owned(),
        other => capitalize(&split_camel(other)),
    };
    Some(text)
}

struct Names<'a, F: Fn(&str) -> Option<String>> {
    me: Option<&'a str>,
    name_of: &'a F,
}

impl<F: Fn(&str) -> Option<String>> Names<'_, F> {
    /// "You", the user's name, or "Someone".
    fn initiator(&self, detail: &Value) -> String {
        let Some(initiator) = detail.get("initiator") else {
            return "Someone".to_owned();
        };
        let identity = initiator
            .get("user")
            .filter(|v| !v.is_null())
            .or_else(|| initiator.get("application").filter(|v| !v.is_null()));
        match identity {
            Some(identity) => {
                let id = identity.get("id").and_then(Value::as_str);
                let name = identity.get("displayName").and_then(Value::as_str);
                match id {
                    Some(id) if Some(id) == self.me => "You".to_owned(),
                    Some(id) => self.of(id, name),
                    None => name.unwrap_or("Someone").to_owned(),
                }
            }
            None => "Someone".to_owned(),
        }
    }

    /// "you", the name in the event, the cached name, or "someone".
    fn of(&self, id: &str, name: Option<&str>) -> String {
        if Some(id) == self.me {
            return "you".to_owned();
        }
        name.filter(|n| !n.is_empty())
            .map(str::to_owned)
            .or_else(|| (self.name_of)(id))
            .unwrap_or_else(|| "someone".to_owned())
    }

    /// "Robin", "Robin and Megan", "Robin, Megan and 3 others".
    fn list(&self, members: Option<&Value>) -> String {
        let names: Vec<String> = members
            .and_then(Value::as_array)
            .map(|members| {
                members
                    .iter()
                    .map(|m| {
                        let id = m.get("id").and_then(Value::as_str).unwrap_or("");
                        self.of(id, m.get("displayName").and_then(Value::as_str))
                    })
                    .collect()
            })
            .unwrap_or_default();
        match names.as_slice() {
            [] => "someone".to_owned(),
            [one] => one.clone(),
            [a, b] => format!("{a} and {b}"),
            [a, b, c] => format!("{a}, {b} and {c}"),
            [a, b, rest @ ..] => format!("{a}, {b} and {} others", rest.len()),
        }
    }
}

fn call_kind(detail: &Value) -> &str {
    detail
        .get("callEventType")
        .and_then(Value::as_str)
        .unwrap_or("call")
}

fn app_name(detail: &Value) -> String {
    detail
        .get("teamsAppDisplayName")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
        .unwrap_or("an app")
        .to_owned()
}

/// `PT1H2M3.5S` → "1 h 2 min", `PT2M3S` → "2 min 3 s", `PT45S` → "45 s".
fn duration(iso: &str) -> Option<String> {
    let rest = iso.strip_prefix("PT")?;
    let (mut h, mut m, mut s) = (0u64, 0u64, 0u64);
    let mut number = String::new();
    for c in rest.chars() {
        match c {
            '0'..='9' | '.' => number.push(c),
            'H' | 'M' | 'S' => {
                let value = number.parse::<f64>().ok()? as u64;
                number.clear();
                match c {
                    'H' => h = value,
                    'M' => m = value,
                    _ => s = value,
                }
            }
            _ => return None,
        }
    }
    Some(match (h, m, s) {
        (0, 0, s) => format!("{s} s"),
        (0, m, 0) => format!("{m} min"),
        (0, m, s) => format!("{m} min {s} s"),
        (h, 0, _) => format!("{h} h"),
        (h, m, _) => format!("{h} h {m} min"),
    })
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// `someNewThing` → "some new thing".
fn split_camel(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_uppercase() {
            out.push(' ');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "48d31887-5fad-4d73-a9f5-3c356e68a038";

    fn d(json: &str) -> String {
        describe(json, Some(ME), |id| {
            (id == "u3").then(|| "Cached Name".to_owned())
        })
        .unwrap()
    }

    #[test]
    fn members() {
        assert_eq!(
            d(
                r##"{"@odata.type":"#microsoft.graph.membersAddedEventMessageDetail",
                  "members":[{"id":"u2","displayName":"Megan Bowen"},{"id":"u3","displayName":null}],
                  "initiator":{"application":null,"user":{"id":"u1","displayName":"Robin Kline"}}}"##
            ),
            "Robin Kline added Megan Bowen and Cached Name"
        );
        assert_eq!(
            d(&format!(
                r##"{{"@odata.type":"#microsoft.graph.membersAddedEventMessageDetail",
                    "members":[{{"id":"{ME}","displayName":"Megan"}}],
                    "initiator":{{"user":{{"id":"u1","displayName":"Robin"}}}}}}"##
            )),
            "Robin added you"
        );
        assert_eq!(
            d(
                r##"{"@odata.type":"#microsoft.graph.membersDeletedEventMessageDetail",
                  "members":[{"id":"u1","displayName":"Robin"}],
                  "initiator":{"user":{"id":"u1","displayName":"Robin"}}}"##
            ),
            "Robin left"
        );
        assert_eq!(
            d(
                r##"{"@odata.type":"#microsoft.graph.membersJoinedEventMessageDetail",
                  "members":[{"id":"x"}]}"##
            ),
            "Someone joined"
        );
    }

    #[test]
    fn renames_calls_and_unknown_events() {
        assert_eq!(
            d(&format!(
                r##"{{"@odata.type":"#microsoft.graph.chatRenamedEventMessageDetail",
                    "chatDisplayName":"Release planning",
                    "initiator":{{"user":{{"id":"{ME}"}}}}}}"##
            )),
            "You renamed the chat to “Release planning”"
        );
        assert_eq!(
            d(
                r##"{"@odata.type":"#microsoft.graph.callEndedEventMessageDetail",
                  "callEventType":"call","callDuration":"PT1M13.0876S"}"##
            ),
            "Call ended · 1 min 13 s"
        );
        assert_eq!(
            d(
                r##"{"@odata.type":"#microsoft.graph.callEndedEventMessageDetail",
                  "callEventType":"meeting","callDuration":"PT1H5M"}"##
            ),
            "Meeting ended · 1 h 5 min"
        );
        assert_eq!(
            d(r##"{"@odata.type":"#microsoft.graph.someBrandNewEventMessageDetail"}"##),
            "Some brand new"
        );
        assert_eq!(describe("not json", None, |_| None), None);
    }

    #[test]
    fn durations() {
        assert_eq!(duration("PT45S").as_deref(), Some("45 s"));
        assert_eq!(duration("PT2M").as_deref(), Some("2 min"));
        assert_eq!(duration("PT2H").as_deref(), Some("2 h"));
        assert_eq!(duration("P1D"), None);
    }
}
