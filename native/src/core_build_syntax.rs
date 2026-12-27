//! Parse Dockerfile instructions before starting any build stages.
use super::*;
pub(super) struct Instruction {
    pub op: String,
    pub raw: String,
    pub inline: Option<(String, bool)>,
}
pub(super) fn instructions(text: &str) -> Result<Vec<Instruction>> {
    let mut result = vec![];
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    while let Some(line) = lines.next() {
        let mut line = line.trim().to_owned();
        if line.is_empty() {
            continue;
        }
        if let Some(comment) = line.strip_prefix('#') {
            let lower = comment.trim().to_ascii_lowercase();
            if let Some(engine) = lower.strip_prefix("syntax=") {
                ensure!(
                    engine.starts_with("docker/dockerfile:1") || engine == "docker/dockerfile",
                    "Custom Dockerfile frontend unsupported"
                );
            }
            ensure!(
                !lower.starts_with("escape=") || lower == "escape=\\",
                "Only backslash escape is supported"
            );
            continue;
        }
        while line.ends_with('\\') {
            line.pop();
            let next = lines
                .find(|s| !s.trim().starts_with('#'))
                .context("Unfinished continuation")?;
            line.push_str(next.trim_end());
        }
        let (op, raw) = line
            .split_once(char::is_whitespace)
            .context("Missing instruction argument")?;
        let op = op.to_ascii_uppercase();
        let mut raw = raw.trim_start().to_owned();
        let mut inline = None;
        if matches!(op.as_str(), "RUN" | "COPY" | "ADD") {
            let (_, body) = flags(&raw)?;
            if let Some(marker) = body.strip_prefix("<<") {
                let (marker, tail) = marker
                    .split_once(char::is_whitespace)
                    .unwrap_or((marker, ""));
                let tabs = marker.starts_with('-');
                let marker = marker.strip_prefix('-').unwrap_or(marker);
                let unquoted = marker.trim_matches(['\'', '"']);
                ensure!(
                    !unquoted.is_empty()
                        && unquoted
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c)),
                    "Invalid heredoc marker"
                );
                let mut content = String::new();
                loop {
                    let row = lines.next().context("Unterminated heredoc")?;
                    let row = if tabs {
                        row.trim_start_matches('\t')
                    } else {
                        row
                    };
                    if row == unquoted {
                        break;
                    }
                    content.push_str(row);
                    content.push('\n');
                }
                let options = &raw[..raw.len() - body.len()];
                if op == "RUN" {
                    ensure!(
                        tail.trim().is_empty(),
                        "RUN heredoc takes a script, without a trailing command"
                    );
                    raw = format!("{options}{content}");
                } else {
                    ensure!(!tail.trim().is_empty(), "Missing heredoc destination");
                    inline = Some((content, marker == unquoted));
                    raw = format!("{options}heredoc {}", tail.trim());
                }
            }
        }
        ensure!(!raw.is_empty(), "Empty instruction");
        result.push(Instruction { op, raw, inline });
    }
    Ok(result)
}
pub(super) fn flags(mut raw: &str) -> Result<(Vec<String>, &str)> {
    let mut v = Vec::new();
    while raw.starts_with("--") {
        let (flag, rest) = raw
            .split_once(char::is_whitespace)
            .context("Missing arguments after options")?;
        v.push(flag.to_string());
        raw = rest.trim_start();
    }
    Ok((v, raw))
}
pub(super) fn words(raw: &str) -> Result<Vec<String>> {
    if raw.starts_with("[\"") || raw.starts_with("[ \"") {
        return Ok(serde_json::from_str(raw)?);
    }
    let mut result = vec![];
    let mut word = String::new();
    let mut quote = None;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' if quote != Some('\'') => {
                word.push(chars.next().context("Missing escaped character")?)
            }
            '\'' | '"' if quote == Some(c) => quote = None,
            '\'' | '"' if quote.is_none() => quote = Some(c),
            c if c.is_whitespace() && quote.is_none() => {
                if !word.is_empty() {
                    result.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(c),
        }
    }
    ensure!(quote.is_none(), "Unterminated quote");
    if !word.is_empty() {
        result.push(word);
    }
    Ok(result)
}
pub(super) fn health(raw: &str) -> Result<Value> {
    let (options, body) = flags(raw)?;
    let mut config = json!({});
    for opt in options {
        let (key, v) = opt.split_once('=').context("Missing health option")?;
        let (key, n) = match key {
            "--interval" => ("Interval", policy::duration(v)?),
            "--timeout" => ("Timeout", policy::duration(v)?),
            "--start-period" => ("StartPeriod", policy::duration(v)?),
            "--retries" => ("Retries", v.parse::<u32>()? as u64),
            _ => anyhow::bail!("Unsupported healthcheck option {key}"),
        };
        ensure!(n > 0, "Positive healthcheck option required");
        config[key] = json!(n);
    }
    config["Test"] = if body.eq_ignore_ascii_case("NONE") {
        json!(["NONE"])
    } else {
        let (prefix, cmd) = body
            .split_once(char::is_whitespace)
            .context("Expected HEALTHCHECK CMD or NONE")?;
        ensure!(
            prefix.eq_ignore_ascii_case("CMD"),
            "Expected HEALTHCHECK CMD"
        );
        let cmd = cmd.trim_start();
        if cmd.starts_with('[') {
            let mut parts: Vec<String> = serde_json::from_str(cmd)?;
            parts.insert(0, "CMD".into());
            json!(parts)
        } else {
            json!(["CMD-SHELL", cmd])
        }
    };
    policy::validate("no", &config)?;
    Ok(config)
}
