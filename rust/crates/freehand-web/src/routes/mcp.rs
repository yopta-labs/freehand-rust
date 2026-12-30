use super::*;
use freehand_core::mcp::{
    get_mcp_server, list_mcp_servers, list_mcp_tools_with_config, manage_worker, oauth,
    update_mcp_server, McpServerConfig,
};
use tokio::sync::watch;

pub(crate) type Logins = std::sync::Mutex<HashMap<String, watch::Receiver<Value>>>;

pub(super) fn server_cards() -> Vec<Value> {
    list_mcp_servers()
        .into_iter()
        .map(|srv| {
            let spec = &srv.config;
            json!({
                "name":srv.name,
                "target":srv.target,
                "kind": if spec.url.is_some() {"url"} else {"command"},
                "persistent":spec.uses_worker(),
                "server_cwd":spec.cwd,
                "idle_s":spec.idle_s,
                "timeout_s":spec.timeout_s,
                "has_pairs":!spec.env.is_empty() || !spec.headers.is_empty(),
                "manual_auth":spec.has_authorization(),
                "signed_in":oauth::signed_in(&srv.name,spec),
            })
        })
        .collect()
}

// A server can echo any part of the original request in its diagnostic text.
fn diagnosis(err: &anyhow::Error) -> &'static str {
    let message = err.to_string();
    if message.contains("HTTP 401") {
        "Sign in to this MCP server or check its Authorization header."
    } else if message.contains("timed out") || message.contains("no answer") {
        "MCP request timed out."
    } else if message.contains("could not start") {
        "Check the MCP command and working directory."
    } else if message.contains("busy") {
        "The MCP server is busy."
    } else if message.contains("redirect") {
        "MCP redirects are not followed. Use the final address."
    } else {
        "MCP connection failed. Check the server configuration."
    }
}

pub(super) async fn handle_mcp_tools(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let req_path = format!("/api/mcp/{name}/tools");
    if let Err(resp) = st.security.verify_get_api(&headers, &req_path, None) {
        return resp;
    }
    let Ok(spec) = get_mcp_server(&name) else {
        return api_error(StatusCode::NOT_FOUND, "not_found", "No such MCP server.");
    };
    let cwd = q.get("cwd").map(Path::new).unwrap_or(&st.launch_cwd);
    let spec = spec.in_directory(cwd);
    match list_mcp_tools_with_config(&name, &spec, 0).await {
        Ok(tools) => {
            let formatted: Vec<Value> = tools
                .into_iter()
                .map(|t| {
                    let desc: String = t
                        .description
                        .unwrap_or_default()
                        .trim()
                        .chars()
                        .take(400)
                        .collect();
                    json!({
                        "name": t.name,
                        "description": desc,
                        "inputSchema": t.input_schema,
                    })
                })
                .collect();
            json_ok(json!({ "tools": formatted }))
        }
        Err(e) => api_error(StatusCode::BAD_GATEWAY, "mcp_error", diagnosis(&e)),
    }
}

fn split_shell_words(input: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut token_started = false;

    for ch in input.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            token_started = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                token_started = true;
            }
            '\'' => {
                in_single = true;
                token_started = true;
            }
            '"' => {
                in_double = true;
                token_started = true;
            }
            c if c.is_whitespace() => {
                if token_started {
                    words.push(std::mem::take(&mut cur));
                    token_started = false;
                }
            }
            c => {
                cur.push(c);
                token_started = true;
            }
        }
    }

    if in_single || in_double || escaped {
        return Err("Unclosed quote in command or environment line.".into());
    }
    if token_started {
        words.push(cur);
    }
    Ok(words)
}

fn parse_mcp_spec_from_body(body: &Value) -> Result<McpServerConfig, String> {
    let mut pairs: BTreeMap<String, String> = BTreeMap::new();
    if let Some(obj) = body.get("pairs").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(vs) = v.as_str() {
                pairs.insert(k.clone(), vs.to_string());
            }
        }
    }
    if let Some(pline) = body.get("pairs_line").and_then(|v| v.as_str()) {
        for entry in split_shell_words(pline)? {
            let Some((k, v)) = entry.split_once('=') else {
                return Err("Use NAME=VALUE for each entry.".into());
            };
            if k.is_empty() {
                return Err("Use NAME=VALUE for each entry.".into());
            }
            pairs.insert(k.to_string(), v.to_string());
        }
    }

    if let Some(url) = body
        .get("url")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("MCP server URL must start with http:// or https://".into());
        }
        let mut headers = pairs;
        if let Some(h_obj) = body.get("headers").and_then(|v| v.as_object()) {
            for (k, v) in h_obj {
                if let Some(vs) = v.as_str() {
                    headers.insert(k.clone(), vs.to_string());
                }
            }
        }
        return Ok(McpServerConfig {
            url: Some(url.to_string()),
            headers,
            persistent: body
                .get("persistent")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            ..Default::default()
        });
    }

    let mut argv: Vec<String> = Vec::new();
    if let Some(cmdline) = body
        .get("command_line")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        argv = split_shell_words(cmdline)?;
    } else if let Some(arr) = body.get("argv").and_then(|v| v.as_array()) {
        for a in arr {
            if let Some(s) = a.as_str() {
                argv.push(s.to_string());
            }
        }
    } else if let Some(cmd) = body
        .get("command")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        argv.push(cmd.trim().to_string());
        if let Some(args_arr) = body.get("args").and_then(|v| v.as_array()) {
            for a in args_arr {
                if let Some(s) = a.as_str() {
                    argv.push(s.to_string());
                }
            }
        }
    }

    if argv.is_empty() {
        return Err("Give the command that starts the server, or its http(s) address.".into());
    }

    let mut env = pairs;
    if let Some(env_obj) = body.get("env").and_then(|v| v.as_object()) {
        for (k, v) in env_obj {
            if let Some(vs) = v.as_str() {
                env.insert(k.clone(), vs.to_string());
            }
        }
    }
    let cwd = body
        .get("server_cwd")
        .or_else(|| body.get("cwd"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string());

    Ok(McpServerConfig {
        command: Some(argv.remove(0)),
        args: argv,
        env,
        cwd,
        persistent: body
            .get("persistent")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        ..Default::default()
    })
}

fn seconds(body: &Value, field: &str) -> Result<Option<u64>, String> {
    if body[field].is_null() {
        return Ok(None);
    }
    body[field]
        .as_u64()
        .filter(|n| (1..=86400).contains(n))
        .map(Some)
        .ok_or_else(|| "MCP timeouts must be 1–86400 seconds".to_owned())
}

fn edited_spec(
    mut body: Value,
    previous: Option<&McpServerConfig>,
) -> Result<McpServerConfig, String> {
    let keep = body["keep_target"] == true;
    if keep {
        let old = previous.ok_or("This MCP server no longer exists.")?;
        if let Some(url) = &old.url {
            body["url"] = json!(url);
        } else {
            body["command"] = json!(old.command);
            body["args"] = json!(old.args);
        }
    }
    let mut spec = parse_mcp_spec_from_body(&body)?;
    spec.timeout_s = seconds(&body, "timeout_s")?;
    if spec.persistent {
        spec.idle_s = seconds(&body, "idle_s")?;
    }
    if let Some(old) = previous.filter(|_| keep) {
        if spec.url != old.url || spec.command != old.command || spec.args != old.args {
            return Err("MCP target changed.".into());
        }
        spec.oauth = old.oauth.clone();
        if body["clear_pairs"] != true && spec.headers.is_empty() && spec.env.is_empty() {
            spec.env = old.env.clone();
            spec.headers = old.headers.clone();
        }
    }
    Ok(spec)
}

async fn action(
    st: &AppState,
    name: &str,
    spec: &McpServerConfig,
    action: &str,
) -> Result<Value, String> {
    match action {
        "stop" | "restart" => manage_worker(name, spec, action)
            .await
            .map_err(|e| diagnosis(&e).into()),
        "status" if spec.uses_worker() => manage_worker(name, spec, action)
            .await
            .map_err(|e| diagnosis(&e).into()),
        "status" => {
            let mut logins = st.mcp_logins.lock().unwrap();
            if let Some(rx) = logins.get(name) {
                let state = rx.borrow().clone();
                if state["state"] == "pending" {
                    return Ok(state);
                }
                logins.remove(name);
                if state["state"] == "failed" {
                    return Ok(state);
                }
            }
            let state = if oauth::signed_in(name, spec) {
                "signed_in"
            } else {
                "configured"
            };
            Ok(json!({"state":state}))
        }
        "logout" => {
            st.mcp_logins.lock().unwrap().remove(name);
            oauth::logout(name)
                .await
                .map_err(|_| "Could not clear MCP authorization.")?;
            Ok(json!({"state":"configured"}))
        }
        "login" => {
            let login = oauth::begin(name, spec, None)
                .await
                .map_err(|e| e.to_string())?;
            let pending = json!({"state":"pending","url":login.link});
            let (tx, rx) = watch::channel(pending.clone());
            st.mcp_logins.lock().unwrap().insert(name.to_owned(), rx);
            tokio::spawn(async move {
                tokio::select! {
                    _ = tx.closed() => {},
                    result = login.complete() => {
                        let state = match result {
                            Ok(()) => json!({"state":"signed_in"}),
                            Err(e) => json!({"state":"failed","message":e.to_string()}),
                        };
                        let _ = tx.send(state);
                    }
                }
            });
            Ok(pending)
        }
        _ => Err("Unknown MCP action".into()),
    }
}

pub(super) async fn handle_mcp(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = st.security.verify_post(&headers) {
        return resp;
    }
    let Some(name) = body["name"]
        .as_str()
        .filter(|n| !n.trim().is_empty())
        .map(|n| n.trim().to_owned())
    else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_name",
            "Missing MCP server name.",
        );
    };
    let cwd = body["project_cwd"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| st.launch_cwd.clone());
    let previous = get_mcp_server(&name).ok();
    if let Some(op) = body["action"].as_str() {
        let Some(spec) = previous else {
            return api_error(StatusCode::NOT_FOUND, "not_found", "No such MCP server.");
        };
        return match action(&st, &name, &spec.in_directory(&cwd), op).await {
            Ok(v) => json_ok(v),
            Err(msg) => api_error(StatusCode::BAD_REQUEST, "bad_mcp", msg),
        };
    }
    let next = if body["remove"] == true {
        None
    } else {
        match edited_spec(body, previous.as_ref()) {
            Ok(spec) => Some(spec),
            Err(msg) => return api_error(StatusCode::BAD_REQUEST, "bad_mcp", msg),
        }
    };
    let cancel_login = previous
        .as_ref()
        .is_some_and(|old| old.invalidates_login(next.as_ref()));
    if let Err(e) = update_mcp_server(&name, next, &cwd).await {
        if e.to_string().contains("busy") {
            return api_error(StatusCode::CONFLICT, "mcp_busy", diagnosis(&e));
        }
        return api_error(StatusCode::BAD_REQUEST, "bad_mcp", e.to_string());
    }
    if cancel_login {
        st.mcp_logins.lock().unwrap().remove(&name);
    }
    json_ok(build_settings_json(&st, &cwd))
}
