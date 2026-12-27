//! Asks a coding agent on this machine one question over the Agent Client Protocol: JSON-RPC, a message a line, on
//! the agent's stdin and stdout. It uses the login the agent already has.
//!
//! The question quotes a diff, which anyone may have written, so the agent gets nothing to act with: an empty
//! directory, no files or terminal of ours, a mode that asks before acting, and no for an answer. If it reaches for a
//! tool all the same, the turn ends and its answer is not used.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

/// How long an agent has to start and answer.
const LIMIT: Duration = Duration::from_secs(300);
/// The error code of an agent nobody has signed in to.
const SIGN_IN: i64 = -32000;

/// The command that starts an agent's ACP server: one of the names known here, or else the command itself. Claude Code
/// and Codex have adapters, whose versions are fixed as npx runs what it downloads.
pub fn command(agent: &str) -> &str {
    match agent {
        "claude" => "npx -y @agentclientprotocol/claude-agent-acp@0.120.1",
        "codex" => "npx -y @agentclientprotocol/codex-acp@2.18.0",
        "antigravity" => "agy acp --process-per-session",
        command => command,
    }
}

struct Agent {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    deadline: Instant,
    next: u64,
    /// What it has said, and what it says that cost.
    answer: String,
    cost: Option<String>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        // npx is only the parent of the agent, so the whole group goes.
        #[cfg(unix)]
        {
            let group = format!("-{}", self.child.id());
            let _ = Command::new("kill").args(["-TERM", "--", &group]).stderr(Stdio::null()).status();
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if !matches!(self.child.try_wait(), Ok(None)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = Command::new("kill").args(["-KILL", "--", &group]).stderr(Stdio::null()).status();
            let _ = self.child.wait();
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Agent {
    fn start(command: &str, directory: &std::path::Path) -> Result<Agent> {
        let mut start = Command::new("sh");
        start.args(["-c", command]).current_dir(directory).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        // Codex reads files without asking, through its shell; the adapter merges this into its configuration.
        start.env("CODEX_CONFIG", r#"{"features": {"shell_tool": false}, "web_search": "disabled"}"#);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut start, 0);
        let mut child = start.spawn().with_context(|| format!("starting {command}"))?;
        let stdin = child.stdin.take().context("the agent's stdin")?;
        let stdout = child.stdout.take().context("the agent's stdout")?;
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Agent { child, stdin, lines, deadline: Instant::now() + LIMIT, next: 0, answer: String::new(), cost: None })
    }

    fn send(&mut self, message: Value) -> Result<()> {
        writeln!(self.stdin, "{message}").and_then(|()| self.stdin.flush()).context("the agent stopped")
    }

    /// Calls a method, and answers what the agent asks and hears what it says until the result comes.
    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next;
        self.next += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        loop {
            let line = match self.lines.recv_timeout(self.deadline.saturating_duration_since(Instant::now())) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => bail!("the agent took longer than {} s", LIMIT.as_secs()),
                Err(RecvTimeoutError::Disconnected) => bail!("the agent stopped before it answered {method}; run its command by hand to see why"),
            };
            // Some print a banner first.
            let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
            match (message["method"].as_str(), message.get("id")) {
                (Some(asked), Some(id)) => {
                    let reply = match asked {
                        "session/request_permission" => json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": refusal(&message["params"]["options"])}}),
                        _ => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "not offered"}}),
                    };
                    self.send(reply)?;
                }
                (Some("session/update"), None) => self.hear(&message["params"])?,
                (Some(_), None) => {}
                (None, _) if message["id"] == json!(id) => {
                    let error = &message["error"];
                    if error["code"] == json!(SIGN_IN) {
                        bail!("the agent is not signed in: start it by hand once and sign in");
                    }
                    if !error.is_null() {
                        bail!("the agent refused {method}: {}", error["message"].as_str().unwrap_or(&error.to_string()));
                    }
                    return Ok(message["result"].clone());
                }
                _ => {}
            }
        }
    }

    fn hear(&mut self, params: &Value) -> Result<()> {
        let update = &params["update"];
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => self.answer.push_str(update["content"]["text"].as_str().unwrap_or("")),
            Some("usage_update") => {
                if let Some(amount) = update["cost"]["amount"].as_f64() {
                    self.cost = Some(format!("{amount:.3} {}", update["cost"]["currency"].as_str().unwrap_or("")));
                }
            }
            Some("tool_call") if update["kind"] != "think" => {
                self.send(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": params["sessionId"]}})).ok();
                let title = update["title"].as_str().unwrap_or("one");
                bail!("the agent reached for a tool ({title}), which reading a diff does not need, so its answer is not used");
            }
            _ => {}
        }
        Ok(())
    }

    /// Sets one of the session's options, and returns them all, as one choice can change what else there is to choose.
    fn set(&mut self, session: &str, option: &str, value: &str) -> Result<Value> {
        let result = self.call("session/set_config_option", json!({"sessionId": session, "configId": option, "value": value}))?;
        Ok(result["configOptions"].clone())
    }
}

/// The answer that rejects: the agent's own option for it, or else calling the turn off.
fn refusal(options: &Value) -> Value {
    let reject = options.as_array().into_iter().flatten().find(|option| option["kind"].as_str().is_some_and(|kind| kind.starts_with("reject")));
    match reject {
        Some(option) => json!({"outcome": "selected", "optionId": option["optionId"]}),
        None => json!({"outcome": "cancelled"}),
    }
}

/// The id of the option of a category, and the values it takes, which may be in groups.
fn choices(options: &Value, category: &str) -> Option<(String, Vec<String>)> {
    let option = options.as_array()?.iter().find(|option| option["category"] == category && option["type"] == "select")?;
    let list = |options: &Value| options.as_array().cloned().unwrap_or_default();
    let values = list(&option["options"]).into_iter().flat_map(|choice| if choice["options"].is_array() { list(&choice["options"]) } else { vec![choice] });
    Some((option["id"].as_str()?.to_string(), values.filter_map(|choice| choice["value"].as_str().map(String::from)).collect()))
}

/// Asks an agent one question, and returns all it says.
pub fn ask(agent: &str, model: Option<&str>, question: &str) -> Result<String> {
    let directory = std::env::temp_dir().join(format!("graphfuzz-agent-{}", std::process::id()));
    std::fs::create_dir_all(&directory)?;
    let result = ask_in(&directory.canonicalize()?, command(agent), model, question).with_context(|| format!("asking the agent '{agent}'"));
    std::fs::remove_dir_all(&directory).ok();
    result
}

fn ask_in(directory: &std::path::Path, command: &str, model: Option<&str>, question: &str) -> Result<String> {
    let mut agent = Agent::start(command, directory)?;
    let client = json!({"name": "graphfuzz", "version": env!("CARGO_PKG_VERSION")});
    let about = agent.call("initialize", json!({"protocolVersion": 1, "clientCapabilities": {}, "clientInfo": client}))?;
    if about["protocolVersion"] != json!(1) {
        bail!("it speaks version {} of the protocol, not 1", about["protocolVersion"]);
    }
    let mut session = json!({
        "cwd": directory,
        "mcpServers": [],
        // Claude Code's own: no tools, and none of the user's settings, instructions and servers, which cost tokens too.
        "_meta": {"claudeCode": {"options": {"tools": [], "settingSources": [], "strictMcpConfig": true, "allowDangerouslySkipPermissions": false}}},
    });
    // A coding agent's own instructions are long, and of no use here.
    let prompts = &about["agentCapabilities"]["sessionCapabilities"]["systemPrompt"];
    if prompts.is_object() {
        let mode = if prompts["mode"]["override"].is_object() { "override" } else { "append" };
        let text = "Answer the question from its text alone, in one message. Use no tools and read no files.";
        session["systemPrompt"] = json!({"mode": mode, "content": [{"type": "text", "text": text}]});
    }
    let opened = agent.call("session/new", session)?;
    let id = opened["sessionId"].as_str().context("it opened no session")?.to_string();
    let mut options = opened["configOptions"].clone();

    // The user's own default may be to let the agent do as it likes.
    const ASKING: [&str; 3] = ["read-only", "default", "plan"];
    if let Some((option, modes)) = choices(&options, "mode") {
        let mode = ASKING.iter().find(|mode| modes.iter().any(|known| known == *mode));
        let mode = mode.with_context(|| format!("it has no mode that asks before acting, only {}", modes.join(", ")))?;
        options = agent.set(&id, &option, mode)?;
    } else if let Some(modes) = opened["modes"]["availableModes"].as_array() {
        let mode = ASKING.iter().find(|mode| modes.iter().any(|known| known["id"] == json!(mode)));
        let mode = mode.context("it has no mode that asks before acting")?;
        agent.call("session/set_mode", json!({"sessionId": id, "modeId": mode}))?;
    }
    if let Some(model) = model {
        let (option, models) = choices(&options, "model").context("it lets nobody choose a model; leave --model out")?;
        if !models.iter().any(|known| known == model) {
            bail!("it has no model '{model}', only {}", models.join(", "));
        }
        options = agent.set(&id, &option, model)?;
    }
    // The plan only aims the fuzzer.
    if let Some((option, efforts)) = choices(&options, "thought_level")
        && efforts.iter().any(|effort| effort == "low")
    {
        agent.set(&id, &option, "low")?;
    }

    agent.answer.clear();
    let done = agent.call("session/prompt", json!({"sessionId": id, "prompt": [{"type": "text", "text": question}]}))?;
    match done["stopReason"].as_str() {
        Some("end_turn") => {}
        reason => bail!("it stopped early: {}", reason.unwrap_or("no reason given")),
    }
    let name = about["agentInfo"]["title"].as_str().or(about["agentInfo"]["name"].as_str()).unwrap_or("the agent");
    eprintln!("{name} answered{}", agent.cost.as_ref().map(|cost| format!(", for {cost}")).unwrap_or_default());
    Ok(std::mem::take(&mut agent.answer))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// An agent in shell, whose turn is `turn`: it replies to every request with the id it came with.
    fn asked(name: &str, modes: &str, turn: &str) -> Result<String> {
        let directory = std::env::temp_dir().join(format!("graphfuzz-acp-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory)?;
        let script = r#"
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
say() { printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":%s}}\n' "$1"; }
options='[{"id":"m","category":"mode","type":"select","options":[MODES]},{"id":"e","category":"thought_level","type":"select","options":[{"options":[{"value":"low"}]}]}]'
echo "a banner"
while read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  echo "$line" >> heard
  case "$line" in
    *'"initialize"'*) reply '{"protocolVersion":1,"agentCapabilities":{}}' ;;
    *'"session/new"'*) reply "{\"sessionId\":\"s\",\"configOptions\":$options}" ;;
    *'"session/set_config_option"'*) reply "{\"configOptions\":$options}" ;;
    *'"session/prompt"'*) TURN
      reply '{"stopReason":"end_turn"}' ;;
  esac
done
"#;
        std::fs::write(directory.join("agent.sh"), script.replace("MODES", modes).replace("TURN", turn))?;
        let answer = ask_in(&directory, "sh agent.sh", None, "a question\nof two lines");
        let heard = std::fs::read_to_string(directory.join("heard"))?;
        std::fs::remove_dir_all(&directory).ok();
        answer.map(|answer| format!("{answer}\n{heard}"))
    }

    const MODES: &str = r#"{"value":"auto"},{"value":"default"}"#;

    #[test]
    fn an_agent_is_asked_with_its_hands_tied() {
        let turn = r#"
      say '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"{\"focus\":"}}'
      echo '{"jsonrpc":"2.0","id":77,"method":"session/request_permission","params":{"options":[{"optionId":"y","kind":"allow_once"},{"optionId":"n","kind":"reject_once"}]}}'
      read -r verdict; echo "$verdict" >> heard
      say '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"[]}"}}'"#;
        let answer = asked("tied", MODES, turn).unwrap();
        assert!(answer.starts_with("{\"focus\":[]}\n"), "{answer}");
        assert!(answer.contains(r#""configId":"m","value":"default""#) && answer.contains(r#""configId":"e","value":"low""#), "{answer}");
        assert!(answer.contains(r#""outcome":"selected","optionId":"n""#), "{answer}");
    }

    #[test]
    fn an_agent_that_uses_tools_is_not_believed() {
        let turn = r#"say '{"sessionUpdate":"tool_call","toolCallId":"1","title":"cat secrets","kind":"read"}'"#;
        assert!(format!("{:#}", asked("tools", MODES, turn).unwrap_err()).contains("cat secrets"));
        assert!(format!("{:#}", asked("modes", r#"{"value":"yolo"}"#, "").unwrap_err()).contains("yolo"));
    }
}
