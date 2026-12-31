//! ACP v1 transport for DeepSeek Harness. An ACP turn owns one stdio process.
//! Only the server may create a session ID. Never pass MCP servers or client capabilities.
use super::*;

#[derive(Default)]
struct Updates {
    text: String,
    tools: HashMap<String, (String, Value)>,
    denied: Vec<Value>,
}

fn option(params: &Value, kind: &str) -> Option<String> {
    let choices = params["options"].as_array()?;
    let id = nonempty(&choices.iter().find(|v| v["kind"] == kind)?["optionId"])?;
    // A server must not reuse the same ID for e.g. allow_once and allow_always.
    (choices.iter().filter(|v| v["optionId"] == id).count() == 1).then(|| id.to_owned())
}

fn display_tool(title: &str) -> &'static str {
    match title {
        "pwsh" | "bash" => "Bash",
        "read" | "read_image" => "Read",
        "write" => "Write",
        "edit" => "Edit",
        "grep" => "Grep",
        "glob" => "Glob",
        "apply_patch" => "DSH apply_patch",
        _ => "DSH tool",
    }
}

impl Updates {
    fn observe(&mut self, update: &Value, session: &mut Session, emit: impl Fn(Activity)) {
        let id = || nonempty(&update["toolCallId"]).map(str::to_owned);
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") if update["content"]["type"] == "text" => {
                if let Some(chunk) = update["content"]["text"].as_str() {
                    self.text.push_str(chunk);
                }
            }
            Some("usage_update") => {
                if let Some(tokens) = update["used"].as_u64() {
                    session.context_tokens = tokens;
                    emit(Activity::ContextTokens { tokens });
                }
            }
            Some("tool_call") => {
                let (Some(id), Some(title)) = (id(), nonempty(&update["title"])) else {
                    return;
                };
                self.tools
                    .insert(id.clone(), (title.to_owned(), update["rawInput"].clone()));
                emit(Activity::Tool {
                    id,
                    name: display_tool(title).into(),
                    summary: String::new(),
                    done: false,
                    is_error: false,
                });
            }
            Some("tool_call_update")
                if matches!(update["status"].as_str(), Some("completed" | "failed")) =>
            {
                if let Some(id) = id()
                    && let Some((title, _)) = self.tools.remove(&id)
                {
                    emit(Activity::Tool {
                        id,
                        name: display_tool(&title).into(),
                        summary: String::new(),
                        done: true,
                        is_error: update["status"] == "failed",
                    });
                }
            }
            _ => {} // Thoughts, tool outputs and metadata are not assistant text.
        }
    }

    async fn permission(
        &mut self,
        code: &Codex,
        ctx: &ToolContext,
        info: &SessionInfo,
        params: &Value,
    ) -> Value {
        let cancel = || json!({"outcome":{"outcome":"cancelled"}});
        let Some(id) = nonempty(&params["toolCall"]["toolCallId"]) else {
            return cancel();
        };
        let (Some(allow), Some(reject)) =
            (option(params, "allow_once"), option(params, "reject_once"))
        else {
            return cancel();
        };
        let Some((title, input)) = self.tools.get_mut(id) else {
            return cancel();
        };
        if !input.is_object() || params["sessionId"] != info.id {
            return cancel();
        }
        // A permission reference consumes its tool input. It cannot be replayed.
        let input = input.take();
        let mode = nonempty(&input["sandbox_permissions"]).unwrap_or("unspecified");
        let why = nonempty(&input["justification"]).unwrap_or("");
        let reason = format!(
            "{} · {} · {}",
            truncate(title, 80),
            truncate(mode, 60),
            truncate(why, 240)
        );
        let tool = display_tool(title);
        let (mut guard, mut wait) =
            OwnerWaitGuard::pair(code, ctx, Some(id.to_owned()), tool, None);
        let permission = Permission {
            tool: tool.to_owned(),
            input,
            reason: Some(reason),
            blocked_path: None,
            suggestions: Vec::new(),
        };
        let selected = match code
            .0
            .approver
            .approve(ctx, info, &permission, &mut wait)
            .await
        {
            Approval::Allow | Approval::AllowAlways => {
                guard.outcome = WaitOutcome::Allowed;
                allow
            }
            Approval::Deny { message } => {
                self.denied.push(json!({"tool":tool,"reason":message}));
                guard.outcome = WaitOutcome::Denied;
                reject
            }
        };
        json!({"outcome":{"outcome":"selected","optionId":selected}})
    }
}

impl Rpc<'_> {
    async fn acp(
        &mut self,
        method: &str,
        params: Value,
        mut active: Option<(&mut Session, &mut Updates)>,
    ) -> Result<Value, BoxError> {
        self.next_id += 1;
        let expected = self.next_id;
        write_line(
            &mut self.stdin,
            json!({"jsonrpc":"2.0","id":expected,"method":method,"params":params}),
        )
        .await?;
        loop {
            let line = self
                .lines
                .next_line()
                .await?
                .ok_or("DeepSeek Harness closed stdout")?;
            let m: Value = serde_json::from_str(&line)?;
            if m["jsonrpc"] != "2.0" {
                return Err("Invalid ACP response".into());
            }
            let Some(name) = m["method"].as_str() else {
                if m["id"] != expected {
                    continue;
                }
                if let Some(result) = m.get("result") {
                    return Ok(result.clone());
                }
                // Do not expose stderr, credentials, tool data or provider payloads in the tape.
                let code = m["error"]["code"].as_i64().unwrap_or_default();
                return Err(format!("DeepSeek Harness {method} failed ({code}). Check the ACP profile, model and login.").into());
            };
            let params = &m["params"];
            if let Some(id) = m.get("id") {
                let response = if name == "session/request_permission" {
                    let result = if let Some((session, state)) = active.as_mut() {
                        tokio::select! {
                            _ = wait_leader(self.child) => return Err("DeepSeek Harness exited during approval".into()),
                            result = state.permission(self.code, self.ctx, &session.info, params) => result,
                        }
                    } else {
                        json!({"outcome":{"outcome":"cancelled"}})
                    };
                    json!({"jsonrpc":"2.0","id":id,"result":result})
                } else {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported client request"}})
                };
                write_line(&mut self.stdin, response).await?;
            } else if name == "session/update"
                && let Some((session, state)) = active.as_mut()
                && params["sessionId"] == session.info.id
            {
                state.observe(&params["update"], session, |activity| {
                    self.code.emit(self.ctx, activity)
                });
            }
        }
    }

    pub(super) async fn dsh_turn(
        &mut self,
        turn: &mut Turn,
        prompt: &str,
    ) -> Result<Option<ResultMessage>, BoxError> {
        let setup = async {
            let hello = self
                .acp(
                    "initialize",
                    json!({
                        "protocolVersion": 1, "clientCapabilities": {},
                        "clientInfo": {"name": "cortana", "version": env!("CARGO_PKG_VERSION")}
                    }),
                    None,
                )
                .await?;
            if hello["protocolVersion"] != 1
                || !hello["agentCapabilities"]["sessionCapabilities"]["resume"].is_object()
            {
                return Err::<String, BoxError>(
                    "DeepSeek Harness requires ACP v1 with session/resume".into(),
                );
            }
            let info = &turn.session.info;
            let mut params = json!({"cwd":info.cwd,"mcpServers":[]});
            if turn.flight.is_some() {
                params["sessionId"] = json!(info.id);
                self.acp("session/resume", params, None).await?;
                Ok(info.id.clone())
            } else {
                let created = self.acp("session/new", params, None).await?;
                Ok(nonempty(&created["sessionId"])
                    .ok_or("No ACP session ID")?
                    .to_owned())
            }
        };
        let id = time::timeout(Duration::from_secs(45), setup)
            .await
            .map_err(|_| "DeepSeek Harness startup timed out")??;
        turn.identify(&self.code.0.sessions, &id, prompt).await?;
        self.code.emit(
            self.ctx,
            Activity::Session {
                session_id: id.clone(),
            },
        );
        let started = Instant::now();
        let mut updates = Updates::default();
        let result = self
            .acp(
                "session/prompt",
                json!({"sessionId":id,"prompt":[{"type":"text","text":prompt}]}),
                Some((&mut turn.session, &mut updates)),
            )
            .await;
        let _ = time::timeout(
            Duration::from_secs(5),
            self.acp("session/close", json!({"sessionId":id}), None),
        )
        .await;
        let (status, text) = match result {
            Ok(end) if end["stopReason"] == "end_turn" && !updates.text.trim().is_empty() => {
                ("success", updates.text)
            }
            Ok(end) => (
                "error",
                format!(
                    "DeepSeek Harness stopped ({})\n{}",
                    end["stopReason"].as_str().unwrap_or("unknown"),
                    updates.text
                ),
            ),
            Err(e) => ("error", e.to_string()),
        };
        Ok(Some(ResultMessage {
            status,
            text,
            duration_ms: started.elapsed().as_millis() as u64,
            denied: updates.denied,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_unambiguous_one_shot_options_are_selected() {
        let params = json!({"options": [
            {"kind": "allow_always", "optionId": "persist"},
            {"kind": "allow_once", "optionId": "a"},
            {"kind": "reject_once", "optionId": "d"}
        ]});
        assert_eq!(option(&params, "allow_once").as_deref(), Some("a"));
        assert_eq!(option(&params, "reject_once").as_deref(), Some("d"));
        let duplicate = json!({"options": [
            {"kind": "allow_once", "optionId": "a"},
            {"kind": "allow_always", "optionId": "a"}
        ]});
        assert!(option(&duplicate, "allow_once").is_none());
        assert!(
            option(
                &json!({"options":[{"kind":"allow_always","optionId":"a"}]}),
                "allow_once"
            )
            .is_none()
        );
    }
}
