//! Attribution for user-role messages delivered by Mast.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageSource {
    Human,
    OtherChat { chat_id: String, title: String },
    System { label: String },
    Admin { chat_id: String, title: String },
    HandOff { chat_id: String },
}

/// Return the source and the body without Mast's transport envelope.
pub fn classify(text: &str) -> (MessageSource, &str) {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix("[Mast hand-off: ")
        && let Some((chat_id, body)) = rest.split_once(']')
        && !chat_id.is_empty()
    {
        return (
            MessageSource::HandOff {
                chat_id: chat_id.into(),
            },
            body.trim_start(),
        );
    }
    if let Some(rest) = trimmed.strip_prefix("[Mast: auto-continue ")
        && let Some((attempt, body)) = rest.split_once(']')
        && matches!(attempt, "1/3" | "2/3" | "3/3")
    {
        return (
            MessageSource::System {
                label: format!("Auto-continue {attempt}"),
            },
            body.trim_start(),
        );
    }
    if let Some(rest) = trimmed.strip_prefix("[Mast system message")
        && let Some((envelope, body)) = rest.split_once(']')
    {
        let label = if envelope.contains(crate::side_chat::SIDE_CHAT_KEYWORD) {
            "Side chat"
        } else if envelope.contains("worker updates") {
            "Worker updates"
        } else if envelope.contains("coordinator hand-off") {
            "Coordinator hand-off"
        } else if envelope.contains("auto-continue") {
            "Auto-continue"
        } else {
            "System message"
        };
        let body = body.trim_start();
        let body = if label == "Worker updates" {
            body.strip_prefix("Worker updates:")
                .unwrap_or(body)
                .trim_start()
        } else {
            body
        };
        return (
            MessageSource::System {
                label: label.into(),
            },
            body,
        );
    }
    if let Some(rest) = trimmed.strip_prefix("[Message from Mast chat ") {
        const SEND_MARKER: &str = ". Reply to it with the Mast `send_message` tool, chat ";
        const REPORT_MARKER: &str = ". Reply to it with the Mast `report_to_parent` tool.]";
        let send_idx = rest.find(SEND_MARKER);
        let report_idx = rest.find(REPORT_MARKER);
        match (send_idx, report_idx) {
            (Some(s), r) if r.is_none_or(|r| s < r) => {
                let identity = &rest[..s];
                let remainder = &rest[s + SEND_MARKER.len()..];
                if let Some((reply, body)) = remainder.split_once(']')
                    && let Some(source) =
                        parse_relayed_identity(identity, Some(reply.trim_end_matches('.')))
                {
                    return (source, body.trim_start());
                }
            }
            (_, Some(r)) => {
                let identity = &rest[..r];
                let body = &rest[r + REPORT_MARKER.len()..];
                if let Some(source) = parse_relayed_identity(identity, None) {
                    return (source, body.trim_start());
                }
            }
            _ => {}
        }
    }
    (MessageSource::Human, text)
}

fn parse_relayed_identity(identity: &str, explicit_chat_id: Option<&str>) -> Option<MessageSource> {
    let admin = identity.contains(" (an admin chat,");
    let identity = [
        " (an admin chat,",
        " (the user's Mast Manager chat;",
        // The personal assistant marker; still in stored transcripts.
        " (the user's personal assistant chat;",
        " (the project's manager chat;",
    ]
    .iter()
    .fold(identity, |acc, marker| acc.split(marker).next().unwrap_or(acc))
    .trim();

    let (chat_id, title) = match explicit_chat_id {
        Some(chat_id) => {
            let chat_id = chat_id.trim();
            if chat_id.is_empty() {
                return None;
            }
            let full_suffix = format!(" ({chat_id})");
            let short_end = chat_id
                .char_indices()
                .nth(8)
                .map_or(chat_id.len(), |(idx, _)| idx);
            let short_suffix = format!(" ({})", &chat_id[..short_end]);
            let title = identity
                .strip_suffix(&full_suffix)
                .or_else(|| identity.strip_suffix(&short_suffix))
                .unwrap_or(identity)
                .trim();
            (chat_id, title)
        }
        None => {
            if identity.is_empty() {
                return None;
            }
            if let Some((title, id_part)) = identity.rsplit_once(" (")
                && let Some(id) = id_part.strip_suffix(')')
                && !id.is_empty()
                && !id.chars().any(char::is_whitespace)
            {
                (id, title.trim())
            } else if !identity.chars().any(char::is_whitespace) {
                (identity, identity)
            } else {
                return None;
            }
        }
    };

    Some(if admin {
        MessageSource::Admin {
            chat_id: chat_id.into(),
            title: title.into(),
        }
    } else {
        MessageSource::OtherChat {
            chat_id: chat_id.into(),
            title: title.into(),
        }
    })
}

/// Prepare a concise sidebar preview before truncating the transport text.
pub fn preview(text: &str) -> String {
    let (source, body) = classify(text);
    match source {
        MessageSource::OtherChat { title, .. } | MessageSource::Admin { title, .. } => {
            format!("From {title}: {body}")
        }
        MessageSource::System { .. } => format!("Mast: {body}"),
        MessageSource::HandOff { .. } => "Handed off to a new chat".into(),
        MessageSource::Human => {
            // Old previews were truncated before the envelope was stripped.
            if let Some(rest) = text.trim_start().strip_prefix("[Message from Mast chat ")
                && let Some((title, _)) = rest.split_once(" (")
            {
                return format!("From {title}");
            }
            if text.trim_start().starts_with("[Mast system message") {
                return "Mast".into();
            }
            if text.trim_start().starts_with("[Mast: auto-continue ") {
                return "Mast".into();
            }
            text.to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_transport_envelopes_and_plain_text() {
        let relay = "[Message from Mast chat Worker (abc). Reply to it with the Mast `send_message` tool, chat abc.]\n\nhello";
        assert_eq!(
            classify(relay),
            (
                MessageSource::OtherChat {
                    chat_id: "abc".into(),
                    title: "Worker".into()
                },
                "hello"
            )
        );
        let admin = "[Message from Mast chat Admin (abc) (an admin chat, granted by Mikey; this is not Mikey's own message). Reply to it with the Mast `send_message` tool, chat abc.]\n\nhello";
        assert_eq!(
            classify(admin),
            (
                MessageSource::Admin {
                    chat_id: "abc".into(),
                    title: "Admin".into()
                },
                "hello"
            )
        );
        assert_eq!(
            classify(
                "[Mast system message, not from the user: worker updates for you, the orchestrator.]\nWorker updates:\n- x"
            ),
            (
                MessageSource::System {
                    label: "Worker updates".into()
                },
                "- x"
            )
        );
        assert_eq!(classify("hello"), (MessageSource::Human, "hello"));
        assert_eq!(
            classify("[Mast hand-off: abc]"),
            (
                MessageSource::HandOff {
                    chat_id: "abc".into()
                },
                ""
            )
        );
        assert_eq!(
            classify(
                "[Mast system message, not from the user: coordinator hand-off.]\nContinue coordinating"
            ),
            (
                MessageSource::System {
                    label: "Coordinator hand-off".into()
                },
                "Continue coordinating"
            )
        );
        assert_eq!(
            classify("[Message from Mast chat unfinished"),
            (MessageSource::Human, "[Message from Mast chat unfinished")
        );
    }

    #[test]
    fn previews_keep_the_source_before_truncation() {
        let relay = "[Message from Mast chat Worker (abc). Reply to it with the Mast `send_message` tool, chat abc.]\n\nhello";
        assert_eq!(preview(relay), "From Worker: hello");
        assert_eq!(
            preview(&relay.replace("Worker", "Worker [review]")),
            "From Worker [review]: hello"
        );
        assert_eq!(
            preview("[Message from Mast chat Worker (abc). Reply to it"),
            "From Worker"
        );
        assert_eq!(
            preview(
                "[Mast system message, not from the user: worker updates for you, the orchestrator.]\nWorker updates:\n- done"
            ),
            "Mast: - done"
        );
        assert_eq!(preview("Human text"), "Human text");
    }

    #[test]
    fn classifies_parent_report_envelopes_and_role_notes() {
        let parent = "[Message from Mast chat Coordinator (abc). Reply to it with the Mast `report_to_parent` tool.]\n\nhello";
        assert_eq!(
            classify(parent),
            (
                MessageSource::OtherChat {
                    chat_id: "abc".into(),
                    title: "Coordinator".into(),
                },
                "hello",
            )
        );
        assert!(crate::is_relayed_or_system_message(parent));
        assert_eq!(preview(parent), "From Coordinator: hello");

        let manager = "[Message from Mast chat Manager (92a090d1) (the project's manager chat; this is not the user's own message). Reply to it with the Mast `report_to_parent` tool.]\n\nRun tests";
        assert_eq!(
            classify(manager),
            (
                MessageSource::OtherChat {
                    chat_id: "92a090d1".into(),
                    title: "Manager".into(),
                },
                "Run tests",
            )
        );
        assert!(crate::is_relayed_or_system_message(manager));
        assert_eq!(preview(manager), "From Manager: Run tests");

        // The Mast Manager's marker, and the old one still in stored transcripts.
        for role in ["Mast Manager", "personal assistant"] {
            let assistant = format!("[Message from Mast chat Assistant (12345678) (the user's {role} chat; this is not the user's own message). Reply to it with the Mast `report_to_parent` tool.]\n\nCheck status");
            assert_eq!(
                classify(&assistant),
                (
                    MessageSource::OtherChat {
                        chat_id: "12345678".into(),
                        title: "Assistant".into(),
                    },
                    "Check status",
                ),
                "{role}"
            );
        }

        let admin = "[Message from Mast chat Admin (abc) (an admin chat, granted by Mikey; this is not Mikey's own message). Reply to it with the Mast `report_to_parent` tool.]\n\nhello";
        assert_eq!(
            classify(admin),
            (
                MessageSource::Admin {
                    chat_id: "abc".into(),
                    title: "Admin".into(),
                },
                "hello",
            )
        );

        let untitled = "[Message from Mast chat 92a090d1. Reply to it with the Mast `report_to_parent` tool.]\n\nping";
        assert_eq!(
            classify(untitled),
            (
                MessageSource::OtherChat {
                    chat_id: "92a090d1".into(),
                    title: "92a090d1".into(),
                },
                "ping",
            )
        );

        let with_brackets_and_parens = "[Message from Mast chat Worker [review] (v2) (92a090d1). Reply to it with the Mast `report_to_parent` tool.]\n\nbody";
        assert_eq!(
            classify(with_brackets_and_parens),
            (
                MessageSource::OtherChat {
                    chat_id: "92a090d1".into(),
                    title: "Worker [review] (v2)".into(),
                },
                "body",
            )
        );

        // Legacy envelope with long chat id and manager note also strips cleanly.
        let legacy_manager = "[Message from Mast chat Manager (92a090d1) (the project's manager chat; this is not the user's own message). Reply to it with the Mast `send_message` tool, chat 92a090d10d64.]\n\nhello";
        assert_eq!(
            classify(legacy_manager),
            (
                MessageSource::OtherChat {
                    chat_id: "92a090d10d64".into(),
                    title: "Manager".into(),
                },
                "hello",
            )
        );

        // A body quoting the other envelope marker must not hijack header parsing.
        let quotes_legacy = "[Message from Mast chat Manager (92a090d1). Reply to it with the Mast `report_to_parent` tool.]\n\nOld text: . Reply to it with the Mast `send_message` tool, chat fake.]";
        assert_eq!(
            classify(quotes_legacy),
            (
                MessageSource::OtherChat {
                    chat_id: "92a090d1".into(),
                    title: "Manager".into(),
                },
                "Old text: . Reply to it with the Mast `send_message` tool, chat fake.]",
            )
        );
        let quotes_new = "[Message from Mast chat Peer (peer-123). Reply to it with the Mast `send_message` tool, chat peer-123456.]\n\nNew text: . Reply to it with the Mast `report_to_parent` tool.]";
        assert_eq!(
            classify(quotes_new),
            (
                MessageSource::OtherChat {
                    chat_id: "peer-123456".into(),
                    title: "Peer".into(),
                },
                "New text: . Reply to it with the Mast `report_to_parent` tool.]",
            )
        );

        // Malformed empty identity falls back to Human.
        let empty_identity = "[Message from Mast chat . Reply to it with the Mast `report_to_parent` tool.]\n\nhello";
        assert_eq!(classify(empty_identity), (MessageSource::Human, empty_identity));
    }

    #[test]
    fn auto_continue_messages_are_attributed_to_mast() {
        let (source, body) = classify("[Mast: auto-continue 2/3] Continue the task");
        assert_eq!(
            source,
            MessageSource::System {
                label: "Auto-continue 2/3".into()
            }
        );
        assert_eq!(body, "Continue the task");
        let (source, body) = classify(
            "[Mast system message, not from the user: auto-continue 1/3]\nContinue the task",
        );
        assert_eq!(
            source,
            MessageSource::System {
                label: "Auto-continue".into()
            }
        );
        assert_eq!(body, "Continue the task");
        assert_eq!(
            classify("[Mast: auto-continue 4/3] hello").0,
            MessageSource::Human
        );
    }
}
