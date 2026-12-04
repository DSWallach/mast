//! Work Outline instruction delivery: what an adapter declares it can do
//! (`m0-instruction-delivery.md` section 6, contract 5.4-5.5).
//!
//! Every adapter is `Unsupported` until it opts in explicitly
//! ([`crate::Harness::instruction_support`]). A run whose request carries
//! `instructions` on an adapter that is not `Supported` must fail with
//! [`HarnessError::Capability`] before spawning, never run without them
//! ([`require_instruction_support`]).

use mast_proto::{HarnessId, InstructionTransition, RunRequest};

use crate::HarnessError;

/// Where an adapter places the rendered envelope (drives the Effective
/// Instructions UI copy).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructionChannel {
    /// Appended to the system prompt (Claude Code
    /// `--append-system-prompt-file`).
    SystemPromptAppend,
    /// A developer-instructions field of the session (Codex
    /// `developerInstructions`).
    DeveloperInstructions,
    /// The first prompt of a fresh session (Cursor: the SDK's system prompt
    /// is gated and not kept on resume).
    FirstTurnPrompt,
    /// The mock harness: recorded, not delivered to a model.
    Test,
}

/// How an adapter realizes `InstructionTransition::Replace` at a Turn
/// boundary. Always a new Execution Session; the variant says whether the
/// native conversation survives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructionReplaceStrategy {
    /// Respawn and natively resume with the new envelope (conversation kept).
    RespawnResume,
    /// Resume with the new envelope, then compact so the old instructions
    /// leave the context before the next Turn (conversation summarized).
    CompactSwap,
    /// Start a fresh native session (conversation reset; the user confirms
    /// first, contract 5.7).
    FreshSession,
}

/// The replace strategy a harness declares when it supports instruction
/// delivery, without probing its CLI (clients use it to warn before an
/// Apply that will need a fresh session). `None`: no instruction delivery.
pub fn declared_replace_strategy(harness: HarnessId) -> Option<InstructionReplaceStrategy> {
    match harness {
        HarnessId::Antigravity | HarnessId::ClaudeCode => {
            Some(InstructionReplaceStrategy::RespawnResume)
        }
        HarnessId::Codex | HarnessId::Cursor => Some(InstructionReplaceStrategy::FreshSession),
        // First-turn text: the old envelope stays in the native transcript, and
        // a resume cannot take it out, so a revision change starts fresh.
        HarnessId::Devin
        | HarnessId::Grok
        | HarnessId::Hermes
        | HarnessId::Opencode
        | HarnessId::Pi => Some(InstructionReplaceStrategy::FreshSession),
        _ => None,
    }
}

/// The D-101 warning a Work Outline chat shows on a harness whose model can
/// still see instruction text Mast does not manage.
pub const NO_INSTRUCTION_CHANNEL_WARNING: &str = "This harness has no Mast instruction channel";

/// Whether a harness still reads its own agents files (`CLAUDE.md`,
/// `AGENTS.md`, `GEMINI.md`, `.cursor/rules`, auto-memory) on a Mast run,
/// because its CLI has no switch that turns them off (D-90). Each adapter's
/// [`crate::Harness::reads_native_agent_files`] returns this; clients that
/// have no adapter at hand read it here.
///
/// - Claude Code: `false`. Every non-title run passes `--setting-sources ""`
///   and switches auto-memory off (verified on 2.1.336, F-13).
/// - Codex: `false`. `project_doc_max_bytes: 0` and `features.memories: false`
///   ride every run. The account home's `AGENTS.md` has no switch in Codex
///   0.169; the launch logs it when one is present.
/// - Antigravity: `true`. `agy` 1.5.23 reads `AGENTS.md` and `GEMINI.md` from
///   the worktree and has no flag or setting to stop it (canary run, F-13).
/// - Cursor, OpenCode and the ACP first-turn agents (Devin, Grok, Hermes,
///   Pi): `true`. None of these has a documented switch for every agents
///   file. OpenCode still gets `OPENCODE_DISABLE_CLAUDE_CODE=1`, which stops
///   it reading `~/.claude/CLAUDE.md`.
pub fn declared_reads_native_agent_files(harness: HarnessId) -> bool {
    !matches!(
        harness,
        HarnessId::ClaudeCode | HarnessId::Codex | HarnessId::Mock
    )
}

/// The D-101 warning for a Work Outline chat on `harness`: shown when the
/// harness has no Mast instruction channel or still reads native agents
/// files Mast cannot turn off. A warning only; the chat keeps running.
///
/// Nothing calls this yet: the Start Chat warning chip that shows it is
/// UI work for S4 T13 (D-105), tracked as its own follow-up item.
pub fn native_context_warning(harness: HarnessId) -> Option<&'static str> {
    (declared_replace_strategy(harness).is_none() || declared_reads_native_agent_files(harness))
        .then_some(NO_INSTRUCTION_CHANNEL_WARNING)
}

/// An adapter's declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstructionSupport {
    Unsupported {
        /// Why, in user-facing words.
        reason: String,
        /// The upgrade path, when one exists ("Update Claude Code to …").
        upgrade_hint: Option<String>,
    },
    Supported {
        channel: InstructionChannel,
        replace_strategy: InstructionReplaceStrategy,
        /// Largest rendered envelope the channel accepts, in UTF-8 bytes.
        max_bytes: usize,
    },
}

impl InstructionSupport {
    /// The default declaration of every adapter that has not opted in.
    pub fn no_channel() -> Self {
        Self::Unsupported {
            reason: "this harness has no channel for Work Outline instructions".into(),
            upgrade_hint: None,
        }
    }

    pub fn is_supported(&self) -> bool {
        matches!(self, Self::Supported { .. })
    }
}

/// Defense in depth for adapters' `run()`: a request that carries
/// instructions passes only when `support` is `Supported` and the rendered
/// envelope fits the channel. A request without instructions always passes.
pub fn require_instruction_support(
    harness: HarnessId,
    support: &InstructionSupport,
    request: &RunRequest,
) -> Result<(), HarnessError> {
    let Some(delivery) = &request.instructions else {
        return Ok(());
    };
    match support {
        InstructionSupport::Unsupported {
            reason,
            upgrade_hint,
        } => Err(HarnessError::Capability {
            harness,
            detail: reason.clone(),
            upgrade_hint: upgrade_hint.clone(),
        }),
        InstructionSupport::Supported { max_bytes, .. } => {
            let bytes = delivery.envelope.rendered.len();
            if bytes > *max_bytes {
                Err(HarnessError::Capability {
                    harness,
                    detail: format!(
                        "the instructions are {bytes} bytes; this harness accepts at most \
                         {max_bytes}"
                    ),
                    upgrade_hint: None,
                })
            } else {
                Ok(())
            }
        }
    }
}

/// The verified envelope a first-turn-prompt channel must write ahead of this
/// run's first prompt, or `None` when the native session already carries it.
///
/// Injected on a new native session (`Fresh`) and on an explicit `Replace` to
/// a different revision. A `Continue` (native resume or respawn of a session
/// that already carries this exact revision) never reinjects, so the envelope
/// lands once per revision rather than once per turn. Errors when the rendered
/// text does not match its envelope hash: the channel never writes unverified
/// text.
pub fn first_turn_envelope(
    harness: HarnessId,
    request: &RunRequest,
) -> Result<Option<&str>, HarnessError> {
    let Some(delivery) = &request.instructions else {
        return Ok(None);
    };
    let inject = match &delivery.transition {
        InstructionTransition::Fresh => true,
        InstructionTransition::Replace {
            previous_revision_id,
        } => previous_revision_id != &delivery.envelope.revision_id,
        InstructionTransition::Continue => false,
    };
    if !inject {
        return Ok(None);
    }
    if mast_proto::envelope_sha256(&delivery.envelope.rendered) != delivery.envelope.envelope_sha256
    {
        return Err(HarnessError::Capability {
            harness,
            detail: "the rendered instructions do not match their envelope hash".into(),
            upgrade_hint: None,
        });
    }
    Ok(Some(delivery.envelope.rendered.as_str()))
}

/// `prompt` with the verified `envelope` written ahead of it, one blank line
/// between them. The envelope is a complete `<mast_work_outline_instructions>`
/// block, so the agent can tell it apart from the user's text.
pub fn with_first_turn_envelope(envelope: &str, prompt: &str) -> String {
    format!("{}\n\n{prompt}", envelope.trim_end())
}

/// Run `<exe> <args>` with stdin closed and return its stdout, killing it
/// after `timeout`. Used by the cached instruction-capability probes
/// (`claude --help`, `codex --version`), which are synchronous because
/// [`crate::Harness::instruction_support`] is.
pub(crate) fn bounded_output(
    exe: &std::path::Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> std::io::Result<String> {
    use std::io::Read;
    let mut cmd = std::process::Command::new(exe);
    crate::compose_path(&mut cmd, exe.parent().filter(|d| !d.as_os_str().is_empty()));
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn()?;
    let mut stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        if let Some(stdout) = stdout.as_mut() {
            let _ = stdout.read_to_string(&mut out);
        }
        out
    });
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{} {} timed out", exe.display(), args.join(" ")),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    reader
        .join()
        .map_err(|_| std::io::Error::other("probe output reader panicked"))
}

/// Per-executable-identity cache for instruction-capability probes: a CLI
/// upgraded or downgraded in place changes its modification time or size and
/// is probed again.
#[derive(Default)]
pub(crate) struct ProbeCache {
    slot: std::sync::Mutex<Option<(ProbeKey, InstructionSupport)>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbeKey {
    path: std::path::PathBuf,
    modified: Option<std::time::SystemTime>,
    len: u64,
}

impl ProbeCache {
    pub(crate) fn get(
        &self,
        exe: &std::path::Path,
        probe: impl FnOnce(&std::path::Path) -> InstructionSupport,
    ) -> InstructionSupport {
        let meta = std::fs::metadata(exe).ok();
        let key = ProbeKey {
            path: exe.to_path_buf(),
            modified: meta.as_ref().and_then(|m| m.modified().ok()),
            len: meta.map(|m| m.len()).unwrap_or(0),
        };
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached, support)) = slot.as_ref()
            && *cached == key
        {
            return support.clone();
        }
        let support = probe(exe);
        *slot = Some((key, support.clone()));
        support
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::{InstructionDelivery, InstructionEnvelope, InstructionTransition};

    fn request(rendered: Option<&str>) -> RunRequest {
        let mut request: RunRequest = serde_json::from_value(serde_json::json!({
            "prompt": "p", "model": null, "reasoning": null, "cwd": ".",
            "sandbox": "workspace-write", "resume": null
        }))
        .unwrap();
        request.instructions = rendered.map(|rendered| InstructionDelivery {
            envelope: InstructionEnvelope {
                revision_id: "r".into(),
                revision_hash: "h".into(),
                envelope_version: 1,
                envelope_sha256: "e".into(),
                rendered: rendered.into(),
            },
            transition: InstructionTransition::Fresh,
        });
        request
    }

    #[test]
    fn requests_without_instructions_always_pass() {
        assert!(
            require_instruction_support(
                HarnessId::Cursor,
                &InstructionSupport::no_channel(),
                &request(None)
            )
            .is_ok()
        );
    }

    #[test]
    fn unsupported_adapters_reject_instructions_with_the_upgrade_hint() {
        let support = InstructionSupport::Unsupported {
            reason: "Claude Code is too old".into(),
            upgrade_hint: Some("Update Claude Code".into()),
        };
        let error =
            require_instruction_support(HarnessId::ClaudeCode, &support, &request(Some("x")))
                .unwrap_err();
        match &error {
            HarnessError::Capability {
                harness,
                upgrade_hint,
                ..
            } => {
                assert_eq!(*harness, HarnessId::ClaudeCode);
                assert_eq!(upgrade_hint.as_deref(), Some("Update Claude Code"));
            }
            other => panic!("expected Capability, got {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains("cannot deliver Work Outline instructions"));
        assert!(message.contains("Claude Code is too old"));
    }

    #[test]
    fn supported_adapters_enforce_the_channel_size() {
        let support = InstructionSupport::Supported {
            channel: InstructionChannel::Test,
            replace_strategy: InstructionReplaceStrategy::RespawnResume,
            max_bytes: 4,
        };
        assert!(support.is_supported());
        assert!(
            require_instruction_support(HarnessId::Mock, &support, &request(Some("abcd"))).is_ok()
        );
        assert!(matches!(
            require_instruction_support(HarnessId::Mock, &support, &request(Some("abcde"))),
            Err(HarnessError::Capability { .. })
        ));
    }

    #[test]
    fn adapters_default_to_unsupported() {
        let mock = crate::mock::MockHarness { script: Vec::new() };
        assert!(!crate::Harness::instruction_support(&mock).is_supported());
    }
}

#[cfg(test)]
mod adapter_matrix_tests {
    use super::*;
    use crate::Harness;

    fn instruction_request() -> RunRequest {
        let mut request: RunRequest = serde_json::from_value(serde_json::json!({
            "prompt": "p", "model": null, "reasoning": null, "cwd": "/nonexistent-zeron-cwd",
            "sandbox": "workspace-write", "resume": null
        }))
        .unwrap();
        request.instructions = Some(mast_proto::InstructionDelivery {
            envelope: mast_proto::InstructionEnvelope {
                revision_id: "r".into(),
                revision_hash: "h".into(),
                envelope_version: 1,
                envelope_sha256: "e".into(),
                rendered: "x".into(),
            },
            transition: mast_proto::InstructionTransition::Fresh,
        });
        request
    }

    fn controls() -> crate::RunControls {
        crate::RunControls {
            request_input: Box::new(|_| tokio::sync::oneshot::channel().1),
            steering: tokio::sync::mpsc::channel(1).1,
            interrupt: crate::CancellationToken::new(),
            context_profile: None,
            approval: None,
            user_config: Default::default(),
        }
    }

    /// Harnesses with no instruction channel refuse an instruction-bearing
    /// run with `Capability` before spawning anything (acceptance 12): the
    /// executables below do not exist, so reaching a spawn would surface
    /// `NotInstalled` instead.
    #[tokio::test]
    async fn adapters_without_a_channel_refuse_before_spawning() {
        let missing = "/nonexistent/mast-harness-binary";
        // Every instruction channel is conditional on its CLI being installed, so
        // a missing binary is the no-channel case for each adapter.
        let harnesses: Vec<Box<dyn Harness>> = vec![
            Box::new(crate::acp::AcpHarness::devin().with_executable(missing)),
            Box::new(crate::acp::AcpHarness::grok().with_executable(missing)),
            Box::new(crate::acp::AcpHarness::pi().with_executable(missing)),
        ];
        for harness in harnesses {
            assert!(
                !harness.instruction_support().is_supported(),
                "{:?}",
                harness.id()
            );
            let error = harness.run(instruction_request(), controls()).await.err();
            assert!(
                matches!(error, Some(HarnessError::Capability { .. })),
                "{:?}: {error:?}",
                harness.id()
            );
        }
    }
}

#[cfg(test)]
mod declared_strategy_tests {
    use super::*;

    #[test]
    fn declared_strategies_match_the_adapters() {
        assert_eq!(
            declared_replace_strategy(HarnessId::Codex),
            Some(InstructionReplaceStrategy::FreshSession)
        );
        assert!(matches!(
            crate::codex::instructions::parse_version("codex-cli 9.0.0"),
            InstructionSupport::Supported {
                replace_strategy: InstructionReplaceStrategy::FreshSession,
                ..
            }
        ));
        assert_eq!(
            declared_replace_strategy(HarnessId::ClaudeCode),
            Some(InstructionReplaceStrategy::RespawnResume)
        );
        assert_eq!(
            declared_replace_strategy(HarnessId::Antigravity),
            Some(InstructionReplaceStrategy::RespawnResume)
        );
        assert_eq!(
            declared_replace_strategy(HarnessId::Cursor),
            Some(InstructionReplaceStrategy::FreshSession)
        );
    }

    #[test]
    fn native_agent_files_declarations_and_the_d101_warning() {
        use HarnessId::*;
        for harness in [ClaudeCode, Codex] {
            assert!(!declared_reads_native_agent_files(harness), "{harness:?}");
            assert_eq!(native_context_warning(harness), None, "{harness:?}");
        }
        // The test harness reads no files but has no declared channel either.
        assert!(!declared_reads_native_agent_files(Mock));
        assert!(native_context_warning(Mock).is_some());
        for harness in [Antigravity, Cursor, Devin, Grok, Hermes, Pi, Opencode] {
            assert!(declared_reads_native_agent_files(harness), "{harness:?}");
            assert_eq!(
                native_context_warning(harness),
                Some("This harness has no Mast instruction channel"),
                "{harness:?}"
            );
        }
    }

    /// A launch delivers a revision whenever Mast-global rows exist (D-85),
    /// even on an item with no instructions of its own, and the launch fails
    /// on a harness without a channel. So every real harness must declare
    /// one: Cursor and the ACP agents get the D-101 warning, never a refusal.
    #[test]
    fn every_real_harness_has_an_instruction_channel() {
        use HarnessId::*;
        for harness in [ClaudeCode, Codex, Cursor, Devin, Grok, Hermes, Pi, Opencode, Antigravity] {
            assert!(declared_replace_strategy(harness).is_some(), "{harness:?}");
        }
        use crate::Harness;
        assert!(crate::cursor::CursorHarness::new().instruction_support().is_supported());
    }

    #[test]
    fn native_agent_files_adapter_declarations_match_the_table() {
        use crate::Harness;
        let adapters: Vec<Box<dyn Harness>> = vec![
            Box::new(crate::claude::ClaudeHarness::new()),
            Box::new(crate::codex::CodexHarness::new()),
            Box::new(crate::cursor::CursorHarness::new()),
            Box::new(crate::opencode::OpencodeHarness::new()),
            Box::new(crate::acp::AcpHarness::antigravity()),
            Box::new(crate::acp::AcpHarness::devin()),
            Box::new(crate::acp::AcpHarness::grok()),
            Box::new(crate::acp::AcpHarness::hermes()),
            Box::new(crate::acp::AcpHarness::pi()),
        ];
        for adapter in adapters {
            assert_eq!(
                adapter.reads_native_agent_files(),
                declared_reads_native_agent_files(adapter.id()),
                "{:?}",
                adapter.id()
            );
        }
    }

    fn bare_request() -> RunRequest {
        serde_json::from_value(serde_json::json!({
            "prompt": "p", "model": null, "reasoning": null, "cwd": ".",
            "sandbox": "workspace-write", "resume": null
        }))
        .unwrap()
    }

    #[test]
    fn first_turn_envelope_injects_on_fresh_and_on_a_changed_revision_only() {
        use mast_proto::InstructionTransition;
        let rendered = "<mast_work_outline_instructions revision=\"rev-1\">\nBe brief.\n</mast_work_outline_instructions>\n";
        let request_with = |transition| {
            let mut request = bare_request();
            request.instructions = Some(mast_proto::InstructionDelivery {
                envelope: mast_proto::InstructionEnvelope {
                    revision_id: "rev-1".into(),
                    revision_hash: "hash-1".into(),
                    envelope_version: 1,
                    envelope_sha256: mast_proto::envelope_sha256(rendered),
                    rendered: rendered.into(),
                },
                transition,
            });
            request
        };
        let inject = |transition| {
            first_turn_envelope(HarnessId::Pi, &request_with(transition))
                .unwrap()
                .map(str::to_owned)
        };
        assert_eq!(
            inject(InstructionTransition::Fresh).as_deref(),
            Some(rendered)
        );
        assert_eq!(inject(InstructionTransition::Continue), None);
        assert_eq!(
            inject(InstructionTransition::Replace {
                previous_revision_id: "rev-0".into()
            })
            .as_deref(),
            Some(rendered),
        );
        assert_eq!(
            inject(InstructionTransition::Replace {
                previous_revision_id: "rev-1".into()
            }),
            None,
        );
        assert_eq!(
            first_turn_envelope(HarnessId::Pi, &bare_request()).unwrap(),
            None,
            "a run without instructions has nothing to inject",
        );
    }

    #[test]
    fn first_turn_envelope_refuses_text_that_does_not_match_its_hash() {
        use mast_proto::InstructionTransition;
        let mut request = bare_request();
        request.instructions = Some(mast_proto::InstructionDelivery {
            envelope: mast_proto::InstructionEnvelope {
                revision_id: "rev-1".into(),
                revision_hash: "hash-1".into(),
                envelope_version: 1,
                envelope_sha256: "0".repeat(64),
                rendered:
                    "<mast_work_outline_instructions>tampered</mast_work_outline_instructions>\n"
                        .into(),
            },
            transition: InstructionTransition::Fresh,
        });
        let error = first_turn_envelope(HarnessId::Pi, &request).unwrap_err();
        assert!(error.to_string().contains("envelope hash"), "{error}");
    }
}
