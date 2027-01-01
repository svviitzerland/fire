//! Builds a Dockerfile without Docker: each stage is a VM, and its steps run in there.

use super::{client, image, layers, project::shell, vm::{Temporary, Vm}, Plan};
use crate::cli::Spec;
use anyhow::{bail, ensure, Context, Result};
use fire_proto::{fits, Action, Exec};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A line of a Dockerfile, with the texts that come after it as `<<END`.
#[derive(Clone, Debug, PartialEq)]
struct Step {
    line: usize,
    name: String,
    text: String,
    documents: Vec<Document>,
}

#[derive(Clone, Debug, PartialEq)]
struct Document {
    end: String,
    text: String,
    /// Written as `<<"END"`, so without variables.
    plain: bool,
}

fn parse(text: &str) -> Result<Vec<Step>> {
    let escape = text
        .lines()
        .take_while(|line| line.starts_with('#'))
        .find_map(|line| line[1..].trim().to_lowercase().strip_prefix("escape=").and_then(|value| value.trim().chars().next()))
        .unwrap_or('\\');
    let mut lines = text.lines().enumerate();
    let mut steps = Vec::new();
    while let Some((number, first)) = lines.next() {
        if first.trim().is_empty() || first.trim_start().starts_with('#') {
            continue;
        }
        let mut whole = first.trim().to_owned();
        while whole.ends_with(escape) {
            whole.pop();
            // Comments and empty lines between the parts don't count.
            let Some((_, next)) = lines.find(|(_, line)| !line.trim().is_empty() && !line.trim_start().starts_with('#')) else { break };
            whole += next.trim_end();
        }
        let (name, rest) = whole.split_once(char::is_whitespace).unwrap_or((&whole, ""));
        let name = name.to_uppercase();
        let mut documents = Vec::new();
        if ["RUN", "COPY", "ADD"].contains(&name.as_str()) {
            for word in rest.split_whitespace().filter_map(|word| word.strip_prefix("<<")) {
                let tabs = word.starts_with('-');
                let end = word.trim_start_matches('-').trim_matches(['"', '\'']);
                if end.is_empty() || !end.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)) {
                    continue;
                }
                let mut document = String::new();
                loop {
                    let (_, line) = lines.next().with_context(|| format!("line {}: <<{end} has no end", number + 1))?;
                    let line = if tabs { line.trim_start_matches('\t') } else { line };
                    if line == end {
                        break;
                    }
                    document += line;
                    document.push('\n');
                }
                documents.push(Document { end: end.to_owned(), text: document, plain: word.contains(['"', '\'']) });
            }
        }
        steps.push(Step { line: number + 1, name, text: rest.trim().to_owned(), documents });
    }
    Ok(steps)
}

type Variables = HashMap<String, String>;

/// Puts in the values of `$NAME`, `${NAME}`, `${NAME:-other}` and `${NAME:+other}`.
fn expand(text: &str, variables: &Variables) -> String {
    let mut out = String::new();
    let mut rest = text;
    let mut quoted = false;
    while let Some(at) = rest.find(['$', '\\', '\'']) {
        out += &rest[..at];
        let after = &rest[at + 1..];
        match rest.as_bytes()[at] {
            b'\'' => {
                quoted = !quoted;
                out.push('\'');
                rest = after;
            }
            _ if quoted => {
                out.push_str(&rest[at..at + 1]);
                rest = after;
            }
            b'\\' => {
                let next = after.chars().next();
                if next != Some('$') {
                    out.push('\\');
                }
                out.extend(next);
                rest = &after[next.map_or(0, char::len_utf8)..];
            }
            _ => {
                let plain = after.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(after.len());
                if let Some((inside, end)) = after.strip_prefix('{').and_then(|inside| braces(inside).map(|end| (inside, end))) {
                    let inner = &inside[..end];
                    let name_end = inner.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(inner.len());
                    let (name, change) = inner.split_at(name_end);
                    let value = variables.get(name).map(String::as_str);
                    // With a colon, an empty value counts as none.
                    let (value, change) = match change.strip_prefix(':') {
                        Some(change) => (value.filter(|value| !value.is_empty()), change),
                        None => (value, change),
                    };
                    out += &match (change.chars().next(), value) {
                        (Some('-'), None) | (Some('+'), Some(_)) => expand(&change[1..], variables),
                        (Some('+'), None) => String::new(),
                        (_, value) => value.unwrap_or("").to_owned(),
                    };
                    rest = &inside[end + 1..];
                } else if plain > 0 {
                    out += variables.get(&after[..plain]).map_or("", String::as_str);
                    rest = &after[plain..];
                } else {
                    out.push('$');
                    rest = after;
                }
            }
        }
    }
    out + rest
}

/// Where the brace closes that was open before this text.
fn braces(text: &str) -> Option<usize> {
    let mut depth = 0;
    for (at, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => return Some(at),
            '}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Splits at spaces, and takes off quotes.
fn split(text: &str) -> Vec<String> {
    let (mut words, mut word, mut quote, mut any) = (Vec::new(), String::new(), None, false);
    let mut letters = text.chars();
    while let Some(c) = letters.next() {
        match (c, quote) {
            ('\\', Some('"') | None) => {
                word.extend(letters.next());
                any = true;
            }
            (c, Some(open)) if c == open => quote = None,
            (c, Some(_)) => word.push(c),
            ('"' | '\'', None) => (quote, any) = (Some(c), true),
            (c, None) if c.is_whitespace() => {
                if any {
                    words.push(std::mem::take(&mut word));
                }
                any = false;
            }
            (c, None) => {
                word.push(c);
                any = true;
            }
        }
    }
    if any {
        words.push(word);
    }
    words
}

/// Takes `--name=value` off the start.
fn flags(text: &str) -> (Vec<(String, String)>, &str) {
    let (mut flags, mut rest) = (Vec::new(), text.trim_start());
    while let Some(flag) = rest.strip_prefix("--") {
        let end = flag.find(char::is_whitespace).unwrap_or(flag.len());
        let (name, value) = flag[..end].split_once('=').unwrap_or((&flag[..end], ""));
        flags.push((name.into(), value.into()));
        rest = flag[end..].trim_start();
    }
    (flags, rest)
}

/// The JSON form of a command, such as `["node", "x.js"]`.
fn list(text: &str) -> Option<Vec<String>> {
    text.starts_with('[').then(|| serde_json::from_str(text).ok())?
}

/// What a `.dockerignore` says.
struct Ignore {
    rules: Vec<(String, bool)>,
    exceptions: bool,
}

impl Ignore {
    fn read(file: &Path) -> Ignore {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        let rules: Vec<_> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| match line.strip_prefix('!') {
                Some(line) => (line.trim().to_owned(), false),
                None => (line.to_owned(), true),
            })
            .collect();
        Ignore { exceptions: rules.iter().any(|(_, ignored)| !ignored), rules }
    }

    /// The last rule that fits the path, or a directory above it, decides.
    fn skips(&self, path: &Path) -> bool {
        let path = path.to_string_lossy();
        // Asks whether anything in a directory could be wanted.
        if let Some(dir) = path.strip_suffix("/\0") {
            return !self.exceptions && self.skips(Path::new(dir));
        }
        let parts: Vec<&str> = path.split('/').collect();
        let above: Vec<String> = (1..=parts.len()).map(|count| parts[..count].join("/")).collect();
        let last = self.rules.iter().rev().find(|(rule, _)| above.iter().any(|path| fits(rule, path)));
        last.is_some_and(|(_, ignored)| *ignored)
    }
}

struct Stage {
    name: String,
    base: String,
    steps: Vec<Step>,
}

/// What the steps so far say about the next command.
struct State {
    exec: Exec,
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    ports: Vec<u16>,
    shell: Vec<String>,
}

#[derive(Clone, Debug)]
enum From {
    Project,
    Stage(usize),
    Image(String),
}

/// What a step does to the disk.
#[derive(Debug)]
enum Effect {
    Run { text: String, exec: Exec },
    Copy { sources: Vec<String>, to: String, from: From, owner: Option<String> },
    Write { path: String, text: String },
    Mode { mode: String, path: String },
}

struct Planned {
    effect: Effect,
    /// Names the disk after this effect.
    key: String,
    place: String,
}

struct Outline {
    base: String,
    steps: Vec<Planned>,
    state: State,
    key: String,
}

pub struct Ready {
    pub guard: Temporary,
    pub defaults: Exec,
    pub args: Vec<String>,
    pub port: Option<u16>,
}

struct Build<'a> {
    dir: &'a Path,
    ignore: Ignore,
    stages: Vec<Stage>,
    /// Values from before the first FROM.
    global: Variables,
    /// Values from -e, which also set an ARG with that name.
    given: Variables,
    spec: &'a dyn Fn() -> Spec,
    /// Stages that others copy from.
    done: HashMap<String, Temporary>,
}

/// Steps that take less time than this are done again.
const SLOW: Duration = Duration::from_secs(1);

/// `name` is for the VM of the last stage.
pub fn build(file: &Path, dir: &Path, name: String, env: &[String], spec: &dyn Fn() -> Spec) -> Result<Ready> {
    let text = std::fs::read_to_string(file).with_context(|| file.display().to_string())?;
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
    let platform = format!("linux/{arch}");
    let mut global: Variables = HashMap::new();
    for side in ["TARGET", "BUILD"] {
        for (key, value) in [("PLATFORM", platform.as_str()), ("OS", "linux"), ("ARCH", arch), ("VARIANT", "")] {
            global.insert(format!("{side}{key}"), value.into());
        }
    }
    let given: Variables = env.iter().filter_map(|pair| pair.split_once('=')).map(|(key, value)| (key.into(), value.into())).collect();
    let mut stages: Vec<Stage> = Vec::new();
    for step in parse(&text)? {
        match (step.name.as_str(), stages.last_mut()) {
            ("FROM", _) => {
                let text = expand(&step.text, &global);
                let (_, rest) = flags(&text);
                let words: Vec<&str> = rest.split_whitespace().collect();
                let name = match words[..] {
                    [_] => stages.len().to_string(),
                    [_, between, name] if between.eq_ignore_ascii_case("as") => name.to_lowercase(),
                    _ => bail!("line {}: FROM needs an image", step.line),
                };
                stages.push(Stage { name, base: words[0].into(), steps: vec![] });
            }
            ("ARG", None) => {
                for word in split(&expand(&step.text, &global)) {
                    let (key, value) = word.split_once('=').unwrap_or((&word, ""));
                    global.insert(key.into(), given.get(key).map_or(value, String::as_str).into());
                }
            }
            (_, None) => bail!("line {}: the first step has to be FROM", step.line),
            (_, Some(stage)) => stage.steps.push(step),
        }
    }
    ensure!(!stages.is_empty(), "{} is empty", file.display());
    let mut beside = file.as_os_str().to_owned();
    beside.push(".dockerignore");
    let ignore = [PathBuf::from(beside), dir.join(".dockerignore")].into_iter().find(|file| file.is_file());
    let ignore = ignore.map_or(Ignore { rules: vec![], exceptions: false }, |file| Ignore::read(&file));
    let last = stages.len() - 1;
    let mut build = Build { dir, ignore, stages, global, given, spec, done: HashMap::new() };
    let outline = build.outline(last)?;
    let guard = build.make(&outline, Some(name))?;
    let State { exec, entrypoint, cmd, ports, .. } = outline.state;
    let port = exec.env.iter().rev().find_map(|pair| pair.strip_prefix("PORT=")?.parse().ok());
    Ok(Ready { guard, defaults: exec, args: [entrypoint, cmd].concat(), port: port.or(image::main_port(ports.into_iter())) })
}

impl Build<'_> {
    fn find(&self, name: &str, before: usize) -> Option<usize> {
        let name = name.to_lowercase();
        let by_name = self.stages[..before].iter().rposition(|stage| stage.name == name);
        by_name.or(name.parse().ok().filter(|number| *number < before))
    }

    fn outline(&self, number: usize) -> Result<Outline> {
        // A stage that starts from another one first does everything that the other one did.
        let mut chain = vec![number];
        while let Some(parent) = self.find(&self.stages[chain[0]].base, chain[0]) {
            chain.insert(0, parent);
        }
        let base = self.stages[chain[0]].base.clone();
        let image = image::get(&base, false)?;
        let (entrypoint, cmd) = image.command_parts();
        let mut shell = shell("");
        shell.pop();
        let state = State { exec: image.defaults, entrypoint, cmd, ports: image.port.into_iter().collect(), shell };
        let key = layers::key(&[&image.disk.display().to_string(), &(self.spec)().disk.to_string()]);
        let mut outline = Outline { base, steps: vec![], state, key };
        for stage in chain {
            let mut args = Variables::new();
            for step in &self.stages[stage].steps {
                let place = format!("line {} of the Dockerfile: {} {}", step.line, step.name, step.text);
                for effect in self.step(step, stage, &mut outline.state, &mut args).with_context(|| place.clone())? {
                    let inputs = self.inputs(&effect).with_context(|| place.clone())?;
                    outline.key = layers::key(&[&outline.key, &format!("{effect:?}"), &inputs]);
                    outline.steps.push(Planned { effect, key: outline.key.clone(), place: place.clone() });
                }
            }
        }
        Ok(outline)
    }

    /// Describes the files that an effect reads.
    fn inputs(&self, effect: &Effect) -> Result<String> {
        let Effect::Copy { sources, from, .. } = effect else { return Ok(String::new()) };
        match from {
            From::Stage(number) => Ok(self.outline(*number)?.key),
            From::Image(name) => Ok(image::get(name, false)?.disk.display().to_string()),
            From::Project => {
                let root = self.dir.canonicalize()?;
                let mut all = String::new();
                for source in sources {
                    for path in self.search(&root, source)? {
                        all += &layers::hash_files(&root, &path, &|path| self.ignore.skips(path))?;
                    }
                }
                Ok(all)
            }
        }
    }

    /// Does what an earlier deploy hasn't done already.
    fn make(&mut self, outline: &Outline, name: Option<String>) -> Result<Temporary> {
        let known = outline.steps.iter().enumerate().rev().find_map(|(index, step)| Some((index + 1, layers::find(&step.key)?)));
        let (done, disk) = known.map_or((0, None), |(done, disk)| (done, Some(disk)));
        // The command is not used, but an image doesn't need to have one.
        let mut plan = Plan::new((self.spec)(), outline.base.clone(), vec!["-".into()])?;
        plan.disk = disk;
        let guard = plan.boot(name, vec![], true)?;
        if done > 0 {
            eprintln!("Starting after {}", outline.steps[done - 1].place);
        }
        for step in &outline.steps[done..] {
            let start = Instant::now();
            self.apply(&step.effect, &guard.vm).with_context(|| step.place.clone())?;
            if matches!(step.effect, Effect::Run { .. }) && start.elapsed() > SLOW {
                layers::keep(&step.key, &guard.vm);
            }
        }
        Ok(guard)
    }

    /// The VM of a stage or an image that others copy from.
    fn source(&mut self, from: &From) -> Result<Vm> {
        let key = format!("{from:?}");
        if !self.done.contains_key(&key) {
            let guard = match from {
                From::Stage(number) => {
                    let outline = self.outline(*number)?;
                    self.make(&outline, None)?
                }
                From::Image(name) => Plan::new((self.spec)(), name.clone(), vec!["-".into()])?.boot(None, vec![], true)?,
                From::Project => unreachable!("it isn't a VM"),
            };
            self.done.insert(key.clone(), guard);
        }
        Ok(self.done[&key].vm.clone())
    }

    fn apply(&mut self, effect: &Effect, vm: &Vm) -> Result<()> {
        match effect {
            Effect::Run { text, exec } => {
                eprintln!("> {text}");
                let code = client::run(vm, exec.clone())?;
                ensure!(code == 0, "it ended with exit code {code}");
            }
            Effect::Write { path, text } => client::write(vm, path, text.as_bytes())?,
            Effect::Mode { mode, path } => {
                let args = ["chmod", "-R", mode, path].map(String::from).into();
                ensure!(client::run(vm, Exec { args, ..Default::default() })? == 0, "chmod failed");
            }
            Effect::Copy { sources, to, from: From::Project, owner } => {
                let root = self.dir.canonicalize()?;
                for source in sources {
                    for path in self.search(&root, source)? {
                        let full = root.join(&path);
                        if full.is_dir() {
                            client::copy_dir(vm, &full, to, owner.clone(), &|inner| self.ignore.skips(&path.join(inner)))?;
                        } else {
                            client::copy_file(vm, &full, to, owner.clone())?;
                        }
                    }
                }
            }
            Effect::Copy { sources, to, from, owner } => {
                let other = self.source(from)?;
                for source in sources {
                    let found = client::ask(&other, Action::List { pattern: source.clone() })?;
                    ensure!(!found.is_empty() || is_pattern(source), "there is no {source}");
                    for path in found {
                        client::copy_between(&other, &path, vm, to, owner.clone())?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Changes the state, and returns what there is to do on the disk.
    fn step(&self, step: &Step, stage: usize, state: &mut State, args: &mut Variables) -> Result<Vec<Effect>> {
        let mut variables = args.clone();
        variables.extend(state.exec.env.iter().filter_map(|pair| pair.split_once('=')).map(|(key, value)| (key.into(), value.into())));
        let command = |text: &str, shell: &[String]| list(text).unwrap_or_else(|| [shell, &[text.to_owned()]].concat());
        let mut effects = Vec::new();
        match step.name.as_str() {
            "RUN" => {
                let (flags, text) = flags(&step.text);
                for (_, mount) in flags.iter().filter(|(name, _)| name == "mount") {
                    effects.extend(self.mount(&expand(mount, &variables), stage, state)?);
                }
                let run = match &step.documents[..] {
                    [document] if text.split_whitespace().count() == 1 => [&state.shell[..], std::slice::from_ref(&document.text)].concat(),
                    [] => command(text, &state.shell),
                    documents => {
                        let all: String = documents.iter().map(|document| format!("\n{}{}", document.text, document.end)).collect();
                        [&state.shell[..], &[format!("{text}{all}\n")]].concat()
                    }
                };
                // An ENV wins over an ARG of the same name.
                let mut given: Vec<String> = args.iter().map(|(key, value)| format!("{key}={value}")).collect();
                given.sort();
                let exec = Exec { args: run, env: [given, state.exec.env.clone()].concat(), ..state.exec.clone() };
                effects.push(Effect::Run { text: if text.starts_with("<<") { "a script".into() } else { text.into() }, exec });
            }
            "COPY" | "ADD" => effects = self.copy(step, stage, state, &variables)?,
            "ENV" => {
                let text = expand(&step.text, &variables);
                let words = split(&text);
                let pairs = if words.first().is_some_and(|word| word.contains('=')) {
                    words
                } else {
                    // The old form, with one name and the rest of the line.
                    let (key, value) = text.split_once(char::is_whitespace).context("ENV needs NAME=VALUE")?;
                    vec![format!("{key}={}", value.trim())]
                };
                for pair in pairs {
                    let (key, _) = pair.split_once('=').context("ENV needs NAME=VALUE")?;
                    state.exec.env.retain(|old| old.split('=').next() != Some(key));
                    state.exec.env.push(pair);
                }
            }
            "ARG" => {
                for word in split(&expand(&step.text, &variables)) {
                    let (key, value) = match word.split_once('=') {
                        Some((key, value)) => (key, Some(value.to_owned())),
                        None => (word.as_str(), None),
                    };
                    if let Some(value) = self.given.get(key).cloned().or(value).or(self.global.get(key).cloned()) {
                        args.insert(key.into(), value);
                    }
                }
            }
            "WORKDIR" => {
                let dir = split(&expand(&step.text, &variables)).join(" ");
                state.exec.cwd = inside(&state.exec.cwd, &dir);
            }
            "USER" => state.exec.user = expand(&step.text, &variables),
            "SHELL" => state.shell = list(&step.text).context("SHELL needs a list, such as [\"bash\", \"-c\"]")?,
            "CMD" => state.cmd = command(&step.text, &state.shell),
            "ENTRYPOINT" => (state.entrypoint, state.cmd) = (command(&step.text, &state.shell), vec![]),
            "EXPOSE" => {
                let text = expand(&step.text, &variables);
                state.ports = text.split_whitespace().filter_map(|port| port.trim_end_matches("/tcp").parse().ok()).collect();
            }
            "LABEL" | "MAINTAINER" | "HEALTHCHECK" | "STOPSIGNAL" | "VOLUME" | "ONBUILD" => {}
            name => bail!("there is no step {name}"),
        }
        Ok(effects)
    }

    /// Files that are only there for one command are simply copied in. Caches and secrets may be empty.
    fn mount(&self, mount: &str, stage: usize, state: &State) -> Result<Option<Effect>> {
        let fields: Variables = mount.split(',').map(|field| field.split_once('=').unwrap_or((field, ""))).map(|(key, value)| (key.into(), value.into())).collect();
        let get = |names: &[&str]| names.iter().find_map(|name| fields.get(*name)).map(String::as_str);
        if get(&["type"]).unwrap_or("bind") != "bind" {
            return Ok(None);
        }
        let source = get(&["source", "src"]).unwrap_or(".").to_owned();
        let to = inside(&state.exec.cwd, get(&["target", "dst", "destination"]).context("the mount has no target")?);
        Ok(Some(Effect::Copy { sources: vec![source], to, from: self.from(get(&["from"]), stage), owner: None }))
    }

    fn from(&self, name: Option<&str>, stage: usize) -> From {
        match name {
            None => From::Project,
            Some(name) => self.find(name, stage).map_or(From::Image(name.into()), From::Stage),
        }
    }

    fn copy(&self, step: &Step, stage: usize, state: &State, variables: &Variables) -> Result<Vec<Effect>> {
        let text = expand(&step.text, variables);
        let (flags, text) = flags(&text);
        let flag = |name: &str| flags.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
        let mut words = list(text).unwrap_or_else(|| split(text));
        let to = words.pop().filter(|_| !words.is_empty()).context("it needs a source and a destination")?;
        let folder = to.ends_with('/') || to == "." || words.len() > 1;
        let mut to = inside(&state.exec.cwd, &to);
        if folder && !to.ends_with('/') {
            to.push('/');
        }
        let mut documents = step.documents.iter();
        let (mut sources, mut effects) = (Vec::new(), Vec::new());
        for word in words {
            if !word.starts_with("<<") {
                sources.push(word);
                continue;
            }
            let document = documents.next().context("the text is missing")?;
            let path = if folder { format!("{to}{}", document.end) } else { to.clone() };
            let text = if document.plain { document.text.clone() } else { expand(&document.text, variables) };
            effects.push(Effect::Write { path, text });
        }
        if step.name == "ADD" {
            let packed = [".tar", ".tar.gz", ".tgz", ".tar.xz", ".tar.bz2", ".tar.zst"];
            let special = sources.iter().find(|source| source.contains("://") || packed.iter().any(|end| source.ends_with(end)));
            if let Some(source) = special {
                bail!("ADD can't download or unpack {source} (yet). Use RUN with curl or tar");
            }
        }
        if !sources.is_empty() {
            effects.push(Effect::Copy { sources, to: to.clone(), from: self.from(flag("from"), stage), owner: flag("chown").map(String::from) });
        }
        effects.extend(flag("chmod").map(|mode| Effect::Mode { mode: mode.into(), path: to }));
        Ok(effects)
    }

    /// Paths in the project that fit a pattern, as far as `.dockerignore` lets them.
    fn search(&self, root: &Path, source: &str) -> Result<Vec<PathBuf>> {
        let mut found = search(root, source)?;
        found.retain(|path| path.as_os_str().is_empty() || !self.ignore.skips(path) || (self.ignore.exceptions && root.join(path).is_dir()));
        ensure!(!found.is_empty() || is_pattern(source), "there is no {source} in {}, or .dockerignore leaves it out", self.dir.display());
        for path in &found {
            // A link could lead to the files of somebody else.
            ensure!(root.join(path).canonicalize()?.starts_with(root), "{} is outside the project", path.display());
        }
        Ok(found)
    }
}

/// People write `package-lock.json*` for a file that may be missing.
fn is_pattern(source: &str) -> bool {
    source.contains(['*', '?', '['])
}

/// A path in the VM, seen from a directory there.
fn inside(dir: &str, path: &str) -> String {
    if path.starts_with('/') {
        return path.into();
    }
    let path = path.trim_start_matches("./");
    let path = if path == "." { "" } else { path };
    format!("{}/{path}", dir.trim_end_matches('/'))
}

/// Paths in the project that fit a pattern.
fn search(root: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
    let mut found = vec![PathBuf::new()];
    for part in pattern.split('/').filter(|part| !part.is_empty() && *part != ".") {
        ensure!(part != "..", "{pattern} is outside the project");
        let mut next = Vec::new();
        for dir in found {
            if !part.contains(['*', '?', '[']) {
                next.push(dir.join(part));
                continue;
            }
            let Ok(entries) = std::fs::read_dir(root.join(&dir)) else { continue };
            next.extend(entries.flatten().filter(|entry| fits(part, &entry.file_name().to_string_lossy())).map(|entry| dir.join(entry.file_name())));
        }
        found = next;
    }
    found.retain(|path| root.join(path).exists());
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps() {
        let text = "# syntax=x\nFROM a AS b\nRUN one && \\\n  # note\n\n  two\nRUN <<EOF\nset -e\nx\nEOF\ncopy <<-A <<B /x/\n\tin a\n\tA\nB\nCMD [\"x\"]";
        let steps = parse(text).unwrap();
        let names: Vec<_> = steps.iter().map(|step| (step.line, step.name.as_str())).collect();
        assert_eq!(names, [(2, "FROM"), (3, "RUN"), (7, "RUN"), (11, "COPY"), (15, "CMD")]);
        assert_eq!(steps[1].text, "one &&   two");
        let document = |end: &str, text: &str| Document { end: end.into(), text: text.into(), plain: false };
        assert_eq!(steps[2].documents, [document("EOF", "set -e\nx\n")]);
        assert_eq!(steps[3].documents, [document("A", "in a\n"), document("B", "")]);
        assert!(parse("RUN <<X\na").is_err());
    }

    #[test]
    fn variables() {
        let values: Variables = [("A", "1"), ("E", "")].map(|(key, value)| (key.into(), value.into())).into();
        for (text, result) in [
            ("$A-${A}x", "1-1x"), ("${B:-d$A}", "d1"), ("${E:-d}${E-d}", "d"), ("${A:+y}${B:+n}", "y"), ("\\$A $", "$A $"),
            ("'$A' \"$A\"", "'$A' \"1\""), ("${B:-${A}}!", "1!"), ("a\\ b", "a\\ b"),
        ] {
            assert_eq!(expand(text, &values), result, "{text}");
        }
        assert_eq!(split("A=\"1 2\" B='x' c\\ d  \"\""), ["A=1 2", "B=x", "c d", ""]);
        assert_eq!(flags("--from=x --chown=a:b y z"), (vec![("from".into(), "x".into()), ("chown".into(), "a:b".into())], "y z"));
        assert_eq!((inside("/app", "./x/"), inside("/", "."), inside("", "/y")), ("/app/x/".into(), "/".into(), "/y".into()));
    }

    #[test]
    fn ignored_files() {
        let rules = [("node_modules", true), ("**/*.log", true), ("docs/*", true), ("docs/keep.md", false)];
        let ignore = Ignore { rules: rules.map(|(rule, yes)| (rule.into(), yes)).into(), exceptions: true };
        for (path, skipped) in [("node_modules/a/b", true), ("x/node_modules", false), ("a/b.log", true), ("docs/a", true), ("docs/keep.md", false), ("src", false)] {
            assert_eq!(ignore.skips(Path::new(path)), skipped, "{path}");
        }
        assert!(!ignore.skips(Path::new("docs/\0")));
    }
}
