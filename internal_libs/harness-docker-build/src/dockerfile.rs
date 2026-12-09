//! The **Dockerfile parser**: what a build context's Dockerfile is, as instructions.
//!
//! It is a parser and nothing else — no filesystem, no store, no container — because everything a
//! Dockerfile can say is checked against the *state* a build carries, and that state is the builder's.
//! What lives here is the text: continuation lines, comments, the parser directives, the two forms an
//! argument can take (shell and JSON array), and the quoting rules for the instructions that take
//! `key=value` pairs.
//!
//! **What is not implemented is parsed, not ignored.** An instruction this build does not know becomes
//! [`Instruction::Unsupported`] with the name the refusal prints (and the line it was on), because a
//! Dockerfile that silently loses a step builds the wrong image, and the wrong image is worse than a
//! sentence saying which step is missing.

use std::collections::BTreeMap;

/// One instruction, with the line of the Dockerfile it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// The 1-based line the instruction starts on (its first line, for a continued one).
    pub line: usize,
    /// What it says.
    pub instruction: Instruction,
}

/// What a Dockerfile instruction says, in the shape a builder can act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Instruction {
    /// `FROM <image> [AS <name>]`.
    From {
        /// The image reference, as written.
        image: String,
        /// The stage name, when the file named one (harmless for a single stage).
        alias: Option<String>,
    },
    /// `RUN <command>` — `shell_form` means the argument goes to the shell, otherwise it is an argv.
    Run {
        /// The command, either the shell line or the argv.
        command: Vec<String>,
        /// Whether the caller used the shell form (one string, to be run by `SHELL`).
        shell_form: bool,
    },
    /// `COPY <src>… <dest>`.
    Copy {
        /// The sources, as written (relative to the context, or to the previous `WORKDIR`).
        sources: Vec<String>,
        /// Where they land.
        destination: String,
        /// `--chown=<user>:<group>`: who owns what was copied, inside the image.
        chown: Option<String>,
        /// `--from=<stage|image>`: read the sources from **another stage's** filesystem (or an image in
        /// the store) instead of the build context.
        from: Option<String>,
    },
    /// `ADD <src>… <dest>` — local files, or an `http`/`https` URL the builder fetches into a file of
    /// the image's own (see `fetch.rs`); any other scheme is refused.
    Add {
        /// The sources, as written.
        sources: Vec<String>,
        /// Where they land.
        destination: String,
        /// `--chown=<user>:<group>`: who owns what was copied, inside the image.
        chown: Option<String>,
    },
    /// `ENV <key>=<value>…` (or the older `ENV <key> <value>`).
    Env {
        /// The pairs, in order.
        pairs: Vec<(String, String)>,
    },
    /// `ARG <name>[=<default>]`.
    Arg {
        /// The variable's name.
        name: String,
        /// Its default, when the Dockerfile gave one.
        default: Option<String>,
    },
    /// `WORKDIR <path>`.
    Workdir {
        /// The directory, absolute or relative to the current one.
        path: String,
    },
    /// `USER <user>[:<group>]`.
    User {
        /// The user, as written.
        user: String,
    },
    /// `CMD […]` or `CMD …` (shell form keeps the single string).
    Cmd {
        /// The argv, or the one shell string.
        argv: Vec<String>,
    },
    /// `ENTRYPOINT […]` or `ENTRYPOINT …`.
    Entrypoint {
        /// The argv, or the one shell string.
        argv: Vec<String>,
    },
    /// `EXPOSE <port>[/<proto>]…`.
    Expose {
        /// The ports, as written.
        ports: Vec<String>,
    },
    /// `LABEL <key>=<value>…`.
    Label {
        /// The pairs, in order.
        pairs: Vec<(String, String)>,
    },
    /// `VOLUME <path>…` (or the JSON array).
    Volume {
        /// The mount points.
        paths: Vec<String>,
    },
    /// `STOPSIGNAL <signal>` — what `docker stop` sends this image's containers first.
    StopSignal {
        /// The signal, as written (`SIGTERM`, `TERM`, or a number).
        signal: String,
    },
    /// `SHELL ["/bin/bash", "-c"]` — what the shell form of `RUN`/`CMD`/`ENTRYPOINT` uses.
    Shell {
        /// The argv.
        argv: Vec<String>,
    },
    /// `MAINTAINER <name>` — Docker's deprecated author field, stored as the image's `author`.
    Maintainer {
        /// Who the file says maintains it, as written.
        name: String,
    },
    /// `HEALTHCHECK [OPTIONS] CMD <command>` — what a **runner** checks this image's containers with.
    ///
    /// `test` is Docker's own `Test` array (`["NONE"]`, `["CMD-SHELL", "…"]`, `["CMD", …]`) and `options`
    /// are the `--interval=`/`--timeout=`/`--start-period=`/`--retries=` the file wrote, as written, so the
    /// builder can refuse a value it cannot read with the value in the sentence.
    Healthcheck {
        /// Docker's `Test` array.
        test: Vec<String>,
        /// The options, in the order the file wrote them.
        options: Vec<(String, String)>,
    },
    /// `ONBUILD <instruction>` — a trigger **stored** in this image, run when the image is a build's base.
    ///
    /// The argument is kept as written (that is the text Docker stores in `Config.OnBuild` and the text a
    /// child build re-parses), and the inner instruction is parsed when the trigger is stored *and* when it
    /// fires, so an unreadable trigger is refused by the build that writes it rather than by whoever uses
    /// the image next.
    Onbuild {
        /// The instruction to run later, exactly as the file wrote it.
        argument: String,
    },
    /// An instruction this build does not implement; the name is what a refusal prints.
    Unsupported {
        /// The instruction's name, uppercased.
        name: String,
        /// Its argument, as written (for the sentence).
        argument: String,
    },
}

impl Instruction {
    /// The instruction's name, uppercased — what a progress line and a refusal call it.
    pub fn name(&self) -> &str {
        match self {
            Instruction::From { .. } => "FROM",
            Instruction::Run { .. } => "RUN",
            Instruction::Copy { .. } => "COPY",
            Instruction::Add { .. } => "ADD",
            Instruction::Env { .. } => "ENV",
            Instruction::Arg { .. } => "ARG",
            Instruction::Workdir { .. } => "WORKDIR",
            Instruction::User { .. } => "USER",
            Instruction::Cmd { .. } => "CMD",
            Instruction::Entrypoint { .. } => "ENTRYPOINT",
            Instruction::Expose { .. } => "EXPOSE",
            Instruction::Label { .. } => "LABEL",
            Instruction::Volume { .. } => "VOLUME",
            Instruction::Shell { .. } => "SHELL",
            Instruction::StopSignal { .. } => "STOPSIGNAL",
            Instruction::Onbuild { .. } => "ONBUILD",
            Instruction::Healthcheck { .. } => "HEALTHCHECK",
            Instruction::Maintainer { .. } => "MAINTAINER",
            Instruction::Unsupported { name, .. } => name,
        }
    }
}

/// Parse a Dockerfile.
///
/// `line` in every [`Step`] is the first line of the logical instruction, so a refusal about step 7 of
/// a file with continuations names the line an editor shows.
pub fn parse(text: &str) -> Result<Vec<Step>, String> {
    // Only the default escape is read (the directive is refused otherwise), so the character is fixed.
    escape_directive(text)?;
    let escape = "\\";
    let mut steps = Vec::new();
    let mut current: Option<(usize, String)> = None;
    for (index, raw) in text.lines().enumerate() {
        let number = index + 1;
        let line = raw.trim_end();
        // A comment line is dropped, inside a continuation too — Docker's own rule, and the one that
        // makes a commented-out half of a continued instruction work.
        if line.trim_start().starts_with('#') {
            continue;
        }
        let continued = line.ends_with(escape);
        let piece = if continued { line[..line.len() - escape.len()].to_string() } else { line.to_string() };
        match &mut current {
            // The pieces are joined **verbatim**: Docker removes the backslash and the newline and keeps
            // everything else, which is why `RUN echo one\` + `two` runs `echo onetwo` and why the
            // leading spaces of a continued line are the file's business, not the parser's.
            Some((_, joined)) => joined.push_str(&piece),
            None => current = Some((number, piece.clone())),
        }
        if continued {
            continue;
        }
        if let Some((line_number, joined)) = current.take() {
            let joined = joined.trim();
            if joined.is_empty() {
                continue;
            }
            steps.push(Step { line: line_number, instruction: parse_one(joined)? });
        }
    }
    if let Some((line_number, _)) = current {
        return Err(format!("line {line_number}: the instruction is unfinished (it ends with a line continuation)"));
    }
    if steps.is_empty() {
        return Err("the Dockerfile has no instructions".to_string());
    }
    Ok(steps)
}

/// Docker's parser directive for the escape character. Only the default is supported, and saying so is
/// better than parsing the file with the wrong rule.
fn escape_directive(text: &str) -> Result<String, String> {
    for raw in text.lines().take(8) {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Some(rest) = line.strip_prefix('#') else { break };
        let rest = rest.trim();
        if let Some(value) = rest.strip_prefix("escape=") {
            let value = value.trim();
            if value != "\\" {
                return Err(format!(
                    "the Dockerfile asks for '{value}' as its escape character, and this build only reads the default \
                     '\\'"
                ));
            }
            return Ok("\\".to_string());
        }
        // Any other directive (`# syntax=…`, `# check=…`) is about the *client's* builder: it means
        // nothing here, and is skipped rather than refused.
    }
    Ok("\\".to_string())
}

/// One instruction, from one line — the same reading a Dockerfile gets, for the text an image stores in
/// `Config.OnBuild`: a trigger is re-parsed when it fires, exactly as Docker's builder does it.
pub fn parse_one(line: &str) -> Result<Instruction, String> {
    let (name, argument) = match line.split_once(char::is_whitespace) {
        Some((name, argument)) => (name, argument.trim()),
        None => (line, ""),
    };
    let upper = name.to_ascii_uppercase();
    let instruction = match upper.as_str() {
        "FROM" => {
            let words = words(argument)?;
            if words.is_empty() {
                return Err("FROM needs an image".to_string());
            }
            let alias = match words.len() {
                1 => None,
                3 if words[1].eq_ignore_ascii_case("as") => Some(words[2].clone()),
                _ => {
                    return Err(format!(
                        "FROM takes an image and optionally 'AS <name>', and '{}' is neither",
                        argument
                    ))
                }
            };
            Instruction::From { image: words[0].clone(), alias }
        }
        "RUN" => match json_array(argument)? {
            Some(argv) => Instruction::Run { command: argv, shell_form: false },
            None => Instruction::Run { command: vec![argument.to_string()], shell_form: true },
        },
        "CMD" => Instruction::Cmd { argv: json_array(argument)?.unwrap_or_else(|| vec![argument.to_string()]) },
        "ENTRYPOINT" => {
            Instruction::Entrypoint { argv: json_array(argument)?.unwrap_or_else(|| vec![argument.to_string()]) }
        }
        "SHELL" => match json_array(argument)? {
            Some(argv) => Instruction::Shell { argv },
            None => return Err(format!("SHELL takes a JSON array (like [\"/bin/bash\", \"-c\"]), not '{argument}'")),
        },
        "COPY" | "ADD" => {
            let words = words(argument)?;
            let mut chown = None;
            let mut from = None;
            let mut files: Vec<String> = Vec::new();
            for word in &words {
                if let Some(value) = word.strip_prefix("--chown=") {
                    if value.is_empty() {
                        return Err(format!("{upper} --chown needs a user or uid (as `--chown=user:group`)"));
                    }
                    chown = Some(value.to_string());
                    continue;
                }
                if let Some(value) = word.strip_prefix("--from=") {
                    // `COPY --from` is the multi-stage door (§11.1). `ADD --from` is not a Docker
                    // instruction at all, so it is refused by name rather than quietly honoured.
                    if upper == "ADD" {
                        return Err("ADD --from is not a Docker instruction: `COPY --from=<stage> <src> <dest>` is"
                            .to_string());
                    }
                    if value.is_empty() {
                        return Err("COPY --from needs a stage name, a stage index or an image".to_string());
                    }
                    from = Some(value.to_string());
                    continue;
                }
                // `--link`, `--exclude`, a bare `--chown`… none of them is honoured here, and a build that
                // ignored one would produce an image nobody asked for.
                if word.starts_with("--") {
                    return Err(format!("{upper} {word} is not implemented yet in this build"));
                }
                files.push(word.clone());
            }
            // The **last** word is the destination; everything before it is a source.
            if files.len() < 2 {
                return Err(format!("{upper} needs at least one source and a destination"));
            }
            let destination = files.last().cloned().expect("checked above");
            let sources = files[..files.len() - 1].to_vec();
            if upper == "COPY" {
                Instruction::Copy { sources, destination, chown, from }
            } else {
                Instruction::Add { sources, destination, chown }
            }
        }
        "HEALTHCHECK" => {
            // The options are read off the **front** and the command is taken from the raw remainder, not
            // from a re-joined word list: a JSON test is `CMD ["/bin/check", "--quiet"]`, and splitting it
            // into words first would eat its quotes.
            let mut rest = argument.trim();
            let mut options: Vec<(String, String)> = Vec::new();
            while let Some(tail) = rest.strip_prefix("--") {
                let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
                let (option, after) = tail.split_at(end);
                let Some((name, value)) = option.split_once('=') else {
                    return Err(format!("HEALTHCHECK --{option} needs a value (as `--{option}=…`)"));
                };
                match name {
                    "interval" | "timeout" | "start-period" | "start-interval" | "retries" => {
                        options.push((name.to_string(), value.to_string()));
                    }
                    other => {
                        return Err(format!(
                            "HEALTHCHECK --{other} is not an option this build reads (interval, timeout, \
                             start-period, retries)"
                        ))
                    }
                }
                rest = after.trim_start();
            }
            if let Some(tail) = strip_keyword(rest, "NONE") {
                if !options.is_empty() || !tail.is_empty() {
                    return Err("HEALTHCHECK NONE takes no options and no command".to_string());
                }
                Instruction::Healthcheck { test: vec!["NONE".to_string()], options }
            } else if let Some(command) = strip_keyword(rest, "CMD") {
                if command.is_empty() {
                    return Err("HEALTHCHECK CMD needs the command to run".to_string());
                }
                let test = match json_array(command)? {
                    Some(argv) => {
                        let mut test = vec!["CMD".to_string()];
                        test.extend(argv);
                        test
                    }
                    None => vec!["CMD-SHELL".to_string(), command.to_string()],
                };
                Instruction::Healthcheck { test, options }
            } else if rest.is_empty() {
                return Err("HEALTHCHECK needs `CMD <command>` (or `NONE`) after its options".to_string());
            } else {
                return Err(format!(
                    "HEALTHCHECK takes options and `CMD`, and '{rest}' is neither (did you mean \
                     `HEALTHCHECK CMD {rest}`?)"
                ));
            }
        }
        "MAINTAINER" => {
            let name = argument.trim();
            if name.is_empty() {
                return Err("MAINTAINER needs the name it credits".to_string());
            }
            Instruction::Maintainer { name: name.to_string() }
        }
        "ONBUILD" => {
            if argument.trim().is_empty() {
                return Err("ONBUILD needs the instruction it will run later (as `ONBUILD RUN …`)".to_string());
            }
            Instruction::Onbuild { argument: argument.trim().to_string() }
        }
        "ENV" => Instruction::Env { pairs: pairs(argument, "ENV")? },
        "LABEL" => Instruction::Label { pairs: pairs(argument, "LABEL")? },
        "ARG" => {
            let words = words(argument)?;
            let Some(first) = words.first() else {
                return Err("ARG needs a name".to_string());
            };
            match first.split_once('=') {
                Some((name, default)) => {
                    Instruction::Arg { name: name.to_string(), default: Some(default.to_string()) }
                }
                None => Instruction::Arg { name: first.clone(), default: None },
            }
        }
        "WORKDIR" => {
            let words = words(argument)?;
            match words.as_slice() {
                [path] => Instruction::Workdir { path: path.clone() },
                _ => return Err(format!("WORKDIR takes one path, and '{argument}' is not one")),
            }
        }
        "USER" => {
            let words = words(argument)?;
            match words.as_slice() {
                [user] => Instruction::User { user: user.clone() },
                _ => return Err(format!("USER takes one user, and '{argument}' is not one")),
            }
        }
        "EXPOSE" => {
            let words = words(argument)?;
            if words.is_empty() {
                return Err("EXPOSE needs a port".to_string());
            }
            Instruction::Expose { ports: words }
        }
        "STOPSIGNAL" => {
            let words = words(argument)?;
            match words.as_slice() {
                [signal] => Instruction::StopSignal { signal: signal.clone() },
                _ => return Err(format!("STOPSIGNAL takes one signal, and '{argument}' is not one")),
            }
        }
        "VOLUME" => match json_array(argument)? {
            Some(paths) => {
                if paths.is_empty() {
                    return Err("VOLUME needs at least one path".to_string());
                }
                Instruction::Volume { paths }
            }
            None => {
                let words = words(argument)?;
                if words.is_empty() {
                    return Err("VOLUME needs at least one path".to_string());
                }
                Instruction::Volume { paths: words }
            }
        },
        // Everything else is parsed and refused **by name** when the build reaches it: a step that is
        // dropped silently builds the wrong image, which is worse than a sentence.
        _ => Instruction::Unsupported { name: upper, argument: argument.to_string() },
    };
    Ok(instruction)
}

/// `rest` without a leading keyword (case-insensitive), when that is what it starts with.
///
/// The keyword has to be a **word**: `CMD` matches `CMD curl …` and `cmd` alone, and never `CMDLINE`.
fn strip_keyword<'a>(rest: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = rest.trim_start();
    if rest.len() < keyword.len() || !rest[..keyword.len()].eq_ignore_ascii_case(keyword) {
        return None;
    }
    match rest[keyword.len()..].chars().next() {
        None => Some(""),
        Some(character) if character.is_whitespace() => Some(rest[keyword.len()..].trim_start()),
        // A longer word that merely starts with the keyword is not the keyword.
        Some(_) => None,
    }
}

/// The words of an argument, with quoting.
///
/// Docker's own rule for these instructions is a shell-like split: double quotes group (and let a
/// backslash escape), single quotes group literally, and a backslash escapes the next character
/// outside single quotes.
pub fn words(argument: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quoting: Option<char> = None;
    let mut started = false;
    let mut characters = argument.chars().peekable();
    while let Some(character) = characters.next() {
        match (quoting, character) {
            (Some('\''), '\'') => quoting = None,
            (Some('\''), other) => current.push(other),
            (Some('"'), '"') => quoting = None,
            (Some('"'), '\\') => match characters.next() {
                Some(escaped) => current.push(escaped),
                None => return Err("a quoted argument ends with a backslash".to_string()),
            },
            (Some('"'), other) => current.push(other),
            (None, '"') | (None, '\'') => {
                quoting = Some(character);
                started = true;
            }
            (None, '\\') => match characters.next() {
                Some(escaped) => {
                    current.push(escaped);
                    started = true;
                }
                None => return Err("an argument ends with a backslash".to_string()),
            },
            (None, ' ' | '\t') => {
                if started || !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (None, other) => {
                current.push(other);
                started = true;
            }
            // `quoting` is only ever one of the two quote characters; this arm is what makes that a
            // fact the compiler can see.
            (Some(_), other) => current.push(other),
        }
    }
    if quoting.is_some() {
        return Err("an argument has an unclosed quote".to_string());
    }
    if started || !current.is_empty() {
        words.push(current);
    }
    Ok(words)
}

/// The `key=value` pairs `ENV` and `LABEL` take — including the older `ENV key value` form.
fn pairs(argument: &str, instruction: &str) -> Result<Vec<(String, String)>, String> {
    let words = words(argument)?;
    if words.is_empty() {
        return Err(format!("{instruction} needs a value"));
    }
    if !words[0].contains('=') {
        // `ENV key value with spaces`: the rest of the line is the value, which is the form Docker
        // still reads (and the reason this is not just a split on `=`).
        let key = words[0].clone();
        if words.len() < 2 {
            return Err(format!("{instruction} '{key}' has no value"));
        }
        let rest = argument.trim_start();
        let value = match rest.find(char::is_whitespace) {
            Some(index) => rest[index..].trim().to_string(),
            None => String::new(),
        };
        return Ok(vec![(key, value)]);
    }
    let mut pairs = Vec::new();
    for word in words {
        match word.split_once('=') {
            Some((key, value)) if !key.is_empty() => pairs.push((key.to_string(), value.to_string())),
            _ => return Err(format!("{instruction} '{word}' is not a KEY=value pair")),
        }
    }
    Ok(pairs)
}

/// The JSON-array form of an argument, when it is one.
fn json_array(argument: &str) -> Result<Option<Vec<String>>, String> {
    if !argument.trim_start().starts_with('[') {
        return Ok(None);
    }
    let parsed: Vec<String> = serde_json::from_str(argument.trim())
        .map_err(|err| format!("'{argument}' is not the JSON array of strings this instruction takes: {err}"))?;
    Ok(Some(parsed))
}

/// `--build-arg` values as a map, from the API's `buildargs` JSON object.
pub fn build_args(json: Option<&str>) -> Result<BTreeMap<String, String>, String> {
    let Some(json) = json else { return Ok(BTreeMap::new()) };
    if json.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let parsed: BTreeMap<String, serde_json::Value> = serde_json::from_str(json)
        .map_err(|err| format!("`buildargs` is not a JSON object of strings: {err}"))?;
    let mut args = BTreeMap::new();
    for (key, value) in parsed {
        let value = match value {
            serde_json::Value::String(text) => text,
            serde_json::Value::Null => String::new(),
            other => other.to_string(),
        };
        args.insert(key, value);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_instruction_the_engine_implements_is_parsed_into_its_shape() {
        let steps = parse(
            "FROM alpine:3.20 AS base\n\
             RUN echo hi\n\
             RUN [\"/bin/sh\", \"-c\", \"echo hi\"]\n\
             COPY a.txt b.txt /app/\n\
             ADD one.tar /app/\n\
             ENV A=1 B=\"two words\"\n\
             ENV LEGACY the rest of the line\n\
             ARG VERSION=1.2.3\n\
             ARG NO_DEFAULT\n\
             WORKDIR /app\n\
             USER nobody\n\
             EXPOSE 80 443/tcp\n\
             LABEL one=1 two=\"2\"\n\
             VOLUME [\"/data\", \"/cache\"]\n\
             STOPSIGNAL SIGINT\n\
             SHELL [\"/bin/bash\", \"-c\"]\n\
             CMD [\"run\"]\n\
             ENTRYPOINT /entry\n",
        )
        .expect("the Dockerfile parses");

        assert_eq!(steps.len(), 18);
        assert_eq!(steps[0].line, 1);
        assert_eq!(
            steps[0].instruction,
            Instruction::From { image: "alpine:3.20".to_string(), alias: Some("base".to_string()) }
        );
        assert_eq!(
            steps[1].instruction,
            Instruction::Run { command: vec!["echo hi".to_string()], shell_form: true }
        );
        assert_eq!(
            steps[2].instruction,
            Instruction::Run {
                command: vec!["/bin/sh".to_string(), "-c".to_string(), "echo hi".to_string()],
                shell_form: false
            }
        );
        assert_eq!(
            steps[3].instruction,
            Instruction::Copy {
                sources: vec!["a.txt".to_string(), "b.txt".to_string()],
                destination: "/app/".to_string(),
                chown: None,
                from: None,
            }
        );
        assert_eq!(
            steps[4].instruction,
            Instruction::Add {
                sources: vec!["one.tar".to_string()],
                destination: "/app/".to_string(),
                chown: None,
            }
        );
        assert_eq!(
            steps[5].instruction,
            Instruction::Env {
                pairs: vec![("A".to_string(), "1".to_string()), ("B".to_string(), "two words".to_string())]
            }
        );
        assert_eq!(
            steps[6].instruction,
            Instruction::Env { pairs: vec![("LEGACY".to_string(), "the rest of the line".to_string())] }
        );
        assert_eq!(
            steps[7].instruction,
            Instruction::Arg { name: "VERSION".to_string(), default: Some("1.2.3".to_string()) }
        );
        assert_eq!(steps[8].instruction, Instruction::Arg { name: "NO_DEFAULT".to_string(), default: None });
        assert_eq!(steps[9].instruction, Instruction::Workdir { path: "/app".to_string() });
        assert_eq!(steps[10].instruction, Instruction::User { user: "nobody".to_string() });
        assert_eq!(
            steps[11].instruction,
            Instruction::Expose { ports: vec!["80".to_string(), "443/tcp".to_string()] }
        );
        assert_eq!(
            steps[12].instruction,
            Instruction::Label {
                pairs: vec![("one".to_string(), "1".to_string()), ("two".to_string(), "2".to_string())]
            }
        );
        assert_eq!(
            steps[13].instruction,
            Instruction::Volume { paths: vec!["/data".to_string(), "/cache".to_string()] }
        );
        assert_eq!(
            steps[14].instruction,
            Instruction::StopSignal { signal: "SIGINT".to_string() }
        );
        assert_eq!(
            steps[15].instruction,
            Instruction::Shell { argv: vec!["/bin/bash".to_string(), "-c".to_string()] }
        );
        assert_eq!(steps[16].instruction, Instruction::Cmd { argv: vec!["run".to_string()] });
        assert_eq!(steps[17].instruction, Instruction::Entrypoint { argv: vec!["/entry".to_string()] });
    }

    #[test]
    fn comments_blank_lines_continuations_and_case_are_read_the_way_docker_reads_them() {
        let steps = parse(
            "# syntax=docker/dockerfile:1\n\
             # a comment\n\
             \n\
             from alpine\n\
             ENV A=1 \\\n\
             # a comment inside a continuation\n\
                 B=2\n\
             RUN echo one \\\n\
                 two\n",
        )
        .expect("the Dockerfile parses");
        assert_eq!(steps.len(), 3, "{steps:?}");
        assert_eq!(steps[0].line, 4, "the line numbers are the file's own");
        assert_eq!(steps[0].instruction, Instruction::From { image: "alpine".to_string(), alias: None });
        assert_eq!(
            steps[1].instruction,
            Instruction::Env { pairs: vec![("A".to_string(), "1".to_string()), ("B".to_string(), "2".to_string())] }
        );
        match &steps[2].instruction {
            Instruction::Run { command, shell_form: true } => assert_eq!(
                command[0].split_whitespace().collect::<Vec<_>>(),
                vec!["echo", "one", "two"],
                "a continued RUN is one shell line: {command:?}"
            ),
            other => panic!("a RUN, not {other:?}"),
        }
    }

    #[test]
    fn copy_from_names_a_stage_and_add_refuses_it() {
        let steps = parse("FROM base:1 AS builder\nFROM scratch\nCOPY --from=builder /app/bin /out/\n").expect("parses");
        assert_eq!(
            steps[2].instruction,
            Instruction::Copy {
                sources: vec!["/app/bin".to_string()],
                destination: "/out/".to_string(),
                chown: None,
                from: Some("builder".to_string()),
            }
        );
        // `ADD --from` is not a Docker instruction, and `--from` with nothing after it is not a name.
        assert!(parse("FROM base:1\nADD --from=builder /x /y\n").expect_err("ADD --from").contains("COPY --from"));
        assert!(parse("FROM base:1\nCOPY --from= /x /y\n").expect_err("no stage").contains("needs a stage name"));
    }

    #[test]
    fn healthcheck_reads_options_a_shell_command_and_none() {
        let steps = parse("FROM base:1\nHEALTHCHECK --interval=5s --timeout=1s --retries=2 --start-period=1m CMD curl -f http://localhost/\n")
            .expect("parses");
        assert_eq!(
            steps[1].instruction,
            Instruction::Healthcheck {
                test: vec!["CMD-SHELL".to_string(), "curl -f http://localhost/".to_string()],
                options: vec![
                    ("interval".to_string(), "5s".to_string()),
                    ("timeout".to_string(), "1s".to_string()),
                    ("retries".to_string(), "2".to_string()),
                    ("start-period".to_string(), "1m".to_string()),
                ],
            }
        );
        // The JSON form is an argv, which is Docker's `CMD` test rather than a shell line.
        let steps = parse("FROM base:1\nHEALTHCHECK CMD [\"/bin/check\", \"--quiet\"]\n").expect("parses");
        assert_eq!(
            steps[1].instruction,
            Instruction::Healthcheck {
                test: vec!["CMD".to_string(), "/bin/check".to_string(), "--quiet".to_string()],
                options: Vec::new()
            }
        );
        // `NONE` disables a check an image inherited — and takes no options.
        let steps = parse("FROM base:1\nHEALTHCHECK NONE\n").expect("parses");
        assert_eq!(
            steps[1].instruction,
            Instruction::Healthcheck { test: vec!["NONE".to_string()], options: Vec::new() }
        );
        // What the **parser** refuses: a shape it cannot read. The values themselves (`--interval=30` with no
        // unit, `--start-interval`) are the builder's refusals, where the duration is parsed — see
        // `the_things_this_engine_refuses_are_refused_by_name`.
        for (line, expected) in [
            ("HEALTHCHECK --every=5s CMD true", "not an option"),
            ("HEALTHCHECK --interval CMD true", "needs a value"),
            ("HEALTHCHECK NONE --retries=2", "takes no options"),
            ("HEALTHCHECK true", "neither"),
            ("HEALTHCHECK --interval=5s", "needs `CMD <command>`"),
        ] {
            let refused = parse(&format!("FROM base:1\n{line}\n")).expect_err(line);
            assert!(refused.contains(expected), "{line}: {refused}");
        }
    }

    #[test]
    fn maintainer_keeps_the_name_it_credits_and_needs_one() {
        let steps = parse("FROM base:1\nMAINTAINER Someone <someone@example.com>\n").expect("parses");
        assert_eq!(
            steps[1].instruction,
            Instruction::Maintainer { name: "Someone <someone@example.com>".to_string() }
        );
        assert_eq!(steps[1].instruction.name(), "MAINTAINER");
        let refused = parse("FROM base:1\nMAINTAINER\n").expect_err("no name");
        assert!(refused.contains("MAINTAINER needs the name"), "{refused}");
    }

    #[test]
    fn onbuild_keeps_the_instruction_it_will_run_and_needs_one() {
        let steps = parse("FROM base:1\nONBUILD RUN echo later\nONBUILD ENV A=B\n").expect("parses");
        assert_eq!(
            steps[1].instruction,
            Instruction::Onbuild { argument: "RUN echo later".to_string() }
        );
        assert_eq!(steps[1].instruction.name(), "ONBUILD");
        assert_eq!(steps[2].instruction, Instruction::Onbuild { argument: "ENV A=B".to_string() });
        // What a stored trigger is re-parsed with is the same reading, from one line.
        let inner = parse_one("RUN echo later").expect("the trigger's own instruction");
        assert_eq!(inner.name(), "RUN");
        let refused = parse("FROM base:1\nONBUILD\n").expect_err("ONBUILD with nothing after it");
        assert!(refused.contains("ONBUILD needs the instruction"), "{refused}");
    }

    #[test]
    fn an_instruction_this_build_does_not_implement_is_kept_with_its_name() {
        // The parser's job is to *say* what the file asks for: the builder refuses these by name, and
        // dropping them here would build an image the operator did not ask for.
        let steps = parse("FROM scratch\nHEALTHCHECK CMD true\nONBUILD RUN echo hi\n").expect("parses");
        assert_eq!(
            steps[1].instruction,
            Instruction::Healthcheck {
                test: vec!["CMD-SHELL".to_string(), "true".to_string()],
                options: Vec::new()
            }
        );
        assert_eq!(steps[1].instruction.name(), "HEALTHCHECK");
        assert_eq!(steps[2].instruction.name(), "ONBUILD");
        // …and an unknown word is not a crash.
        let steps = parse("FROM scratch\nFLY ME TO THE MOON\n").expect("parses");
        assert_eq!(steps[1].instruction.name(), "FLY");
    }

    #[test]
    fn the_things_that_cannot_be_read_are_refused_with_a_sentence() {
        let refused = parse("FROM alpine\nENV A").expect_err("ENV with no value");
        assert!(refused.contains("no value"), "{refused}");
        let refused = parse("FROM alpine\nWORKDIR one two").expect_err("two paths");
        assert!(refused.contains("one path"), "{refused}");
        let refused = parse("FROM alpine\nRUN [\"unclosed\"").expect_err("bad JSON");
        assert!(refused.contains("JSON array"), "{refused}");
        let refused = parse("FROM alpine\nSHELL /bin/bash").expect_err("shell needs an array");
        assert!(refused.contains("JSON array"), "{refused}");
        // `COPY --from` is served (multi-stage, §11.1); the flags that are not are still refused by name.
        let refused = parse("FROM alpine\nCOPY --link /a /b").expect_err("a flag");
        assert!(refused.contains("--link"), "{refused}");
        let refused = parse("FROM alpine\nRUN echo \\").expect_err("an unfinished line");
        assert!(refused.contains("unfinished"), "{refused}");
        let refused = parse("# escape=`\nFROM alpine\n").expect_err("another escape");
        assert!(refused.contains("escape character"), "{refused}");
        let refused = parse("\n\n").expect_err("no instructions");
        assert!(refused.contains("no instructions"), "{refused}");
        // A shell-form CMD is *text* until the shell runs it, so the quote is not the parser's business;
        // an instruction that splits words is where an unclosed quote is caught.
        let refused = parse("FROM alpine\nCOPY \"unclosed /app/\n").expect_err("an unclosed quote");
        assert!(refused.contains("unclosed quote"), "{refused}");
    }

    #[test]
    fn build_arguments_are_read_from_the_api_s_json_object() {
        let args = build_args(Some(r#"{"A":"1","EMPTY":null,"N":7}"#)).expect("the arguments");
        assert_eq!(args.get("A").map(String::as_str), Some("1"));
        assert_eq!(args.get("EMPTY").map(String::as_str), Some(""));
        assert_eq!(args.get("N").map(String::as_str), Some("7"));
        assert!(build_args(None).expect("no arguments").is_empty());
        assert!(build_args(Some("")).expect("empty").is_empty());
        assert!(build_args(Some("not json")).is_err());
    }

    #[test]
    fn the_word_splitter_handles_quotes_escapes_and_spaces() {
        assert_eq!(words("a b\tc").expect("words"), vec!["a", "b", "c"]);
        assert_eq!(words("\"two words\" 'three words'").expect("words"), vec!["two words", "three words"]);
        assert_eq!(words(r"a\ b c").expect("words"), vec!["a b", "c"]);
        assert_eq!(words("\"\"").expect("words"), vec![""], "an empty quoted word is a word");
        assert!(words("'unclosed").is_err());
    }
}
