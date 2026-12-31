//! Literal search over journal events. One hit record per matching field, not per token or byte.
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use serde_json::Value;
use std::sync::LazyLock;
use tokio_util::sync::CancellationToken;

#[derive(Serialize)]
struct Hit {
    n: usize,
    field: &'static str,
    index: usize,
    count: usize,
}

pub(crate) struct Search {
    pattern: Regex,
    scope: String,
    hits: Vec<Hit>,
    n: Option<usize>,
    fields: [usize; 3],
    pub cancel: CancellationToken,
}

impl Search {
    pub fn new(query: &str, scope: &str) -> Option<Self> {
        if query.is_empty()
            || query.len() > 4096
            || !matches!(
                scope,
                "all" | "chat" | "user" | "assistant" | "command" | "output"
            )
        {
            return None;
        }
        Some(Self {
            pattern: RegexBuilder::new(&regex::escape(query))
                .case_insensitive(true)
                .build()
                .ok()?,
            scope: scope.to_owned(),
            hits: Vec::new(),
            n: None,
            fields: [0; 3],
            cancel: CancellationToken::new(),
        })
    }

    pub fn outputs(&self) -> bool {
        matches!(self.scope.as_str(), "all" | "output")
    }

    pub fn rewind(&mut self, users: usize) {
        self.hits
            .truncate(self.hits.partition_point(|h| h.n < users));
        self.n = users.checked_sub(1);
    }

    fn record(&mut self, field: &'static str, index: usize, text: &str) {
        let Some(n) = self.n else { return };
        if self.scope != "all"
            && self.scope != field
            && !(self.scope == "chat" && matches!(field, "user" | "assistant"))
        {
            return;
        }
        let count = if field == "assistant" && text.contains(['*', '_', '~', '[', '`']) {
            self.pattern.find_iter(&visible_markdown(text)).count()
        } else {
            self.pattern.find_iter(text).count()
        };
        if count > 0 {
            // A command can have both a title and a separate source block in the same step.
            if let Some(last) = self
                .hits
                .last_mut()
                .filter(|h| (h.n, h.field, h.index) == (n, field, index))
            {
                last.count += count;
                return;
            }
            self.hits.push(Hit {
                n,
                field,
                index,
                count,
            });
        }
    }

    pub fn visit(&mut self, event: Value) {
        let text = |key: &str| event[key].as_str().unwrap_or_default();
        match text("type") {
            "user" => {
                if let Some(n) = event["n"].as_u64() {
                    self.n = Some(n as usize);
                    self.fields = [0; 3];
                }
                self.record("user", self.fields[0], text("text"));
                self.fields[0] += 1;
            }
            "assistant" | "finish" => {
                let content = if text("type") == "finish" {
                    text("summary")
                } else {
                    text("text")
                };
                self.record("assistant", self.fields[1], content);
                self.fields[1] += 1;
            }
            "tool" | "shell" => {
                let args = &event["args"];
                let i = self.fields[2];
                if text("name") == freehand_core::questions::NAME {
                    if self.outputs() {
                        self.record(
                            "output",
                            i,
                            &freehand_core::questions::summary(args, text("output")),
                        );
                    }
                    self.fields[2] += 1;
                    return;
                }
                if text("type") == "shell" {
                    self.record("command", i, text("command"));
                } else if text("name") == "bash" {
                    if let Some(desc) = args["description"].as_str() {
                        let desc = desc.split_whitespace().collect::<Vec<_>>().join(" ");
                        self.record("command", i, &desc.chars().take(120).collect::<String>());
                    }
                    self.record("command", i, args["command"].as_str().unwrap_or_default());
                } else {
                    self.record("command", i, &format!("{} {args}", text("name")));
                }
                self.record("output", i, text("output"));
                self.fields[2] += 1;
            }
            _ => {}
        }
    }

    pub fn results(self) -> Value {
        serde_json::json!({"hits":self.hits})
    }
}

// Search the labels, not the link destinations. Keep code literal and line boundaries intact.
fn visible_markdown(source: &str) -> String {
    static INLINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"`([^`]+)`|!\[[^\]]*\]\([^\s)]+\)|\[([^\]]+)\]\([^)]*\)|",
            r"\*\*([^*]+)\*\*|__([^_]+)__|\*([^*\s][^*]*?)\*|~~([^~]+)~~|\b_([^_]+)_\b"
        ))
        .unwrap()
    });
    let mut out = String::with_capacity(source.len());
    let mut fence = None;
    for line in source.lines() {
        let trimmed = line.trim_start();
        if let Some(marker) = fence {
            if trimmed.starts_with(marker) {
                fence = None;
            } else {
                out.push_str(line);
            }
        } else if let Some(marker) = ["```", "~~~"].into_iter().find(|m| trimmed.starts_with(m)) {
            fence = Some(marker);
        } else {
            let mut last = 0;
            for captures in INLINE.captures_iter(line) {
                let m = captures.get(0).unwrap();
                out.push_str(&line[last..m.start()]);
                if let Some(group) = captures.iter().skip(1).flatten().next() {
                    out.push_str(group.as_str());
                }
                last = m.end();
            }
            out.push_str(&line[last..]);
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn search_counts_by_field_and_ignores_rewound_and_hidden_text() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        std::fs::create_dir(dir.join("log")).unwrap();
        let entries = [
            json!({"kind":"user","text":"<context>test</context>TEST"}),
            json!({"kind":"assistant","text":"**Test** `here` [site](https://test.local)"}),
            json!({"kind":"thought","text":"test"}),
            json!({"kind":"tool_call","args":{"command":"test"}}),
            json!({"kind":"tool","args":{"command":"test"},"output":"test Test"}),
            json!({"kind":"user","text":"test"}),
            json!({"kind":"rewind","users":1}),
            json!({"kind":"user","text":"пример"}),
            json!({"kind":"user","text":"TEST","queued":true}),
            json!({"kind":"turn_end","summary":"test"}),
        ];
        std::fs::write(
            dir.join("log/journal.jsonl"),
            entries
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let hits = |q, scope| {
            crate::controller::search_journal(dir, Search::new(q, scope).unwrap()).unwrap()["hits"]
                .clone()
        };
        assert_eq!(hits("test", "all").as_array().unwrap().len(), 5);
        assert_eq!(
            hits("test", "output"),
            json!([{"field":"output","n":0,"index":0,"count":2}])
        );
        assert_eq!(hits("test", "chat").as_array().unwrap().len(), 3);
        assert_eq!(hits("test here", "assistant")[0]["n"], 0);
        assert_eq!(hits("ПРИМЕР", "user")[0]["n"], 1);
        assert_eq!(hits("test", "user")[1]["index"], 1);
        assert_eq!(hits(".*", "command"), json!([]));
        assert!(Search::new("x", "hidden").is_none());
    }
}
