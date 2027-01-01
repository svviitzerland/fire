//! Looks at a file or a directory, and knows how to install, build and start what is in it.

use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::fs;
use std::path::Path;

const PYTHON: &str = "python:3.13-slim";

#[derive(Debug, Default, PartialEq)]
pub struct Recipe {
    /// What it is, for people.
    pub kind: String,
    pub image: String,
    pub install: Option<String>,
    pub build: Option<String>,
    pub start: Vec<String>,
    /// Directories that come from installing or building, and could be for another system.
    pub skip: Vec<&'static str>,
    /// The files that decide which packages get installed. Empty if it could depend on anything.
    pub lists: Vec<&'static str>,
}

fn words(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
}

pub fn shell(command: &str) -> Vec<String> {
    words(&["sh", "-c", command])
}

pub fn recipe(path: &Path) -> Result<Recipe> {
    if path.is_file() {
        return file(path);
    }
    let has = |name: &str| path.join(name).is_file();
    let found = if has("package.json") {
        node(path)?
    } else if has("deno.json") || has("deno.jsonc") {
        deno(path)?
    } else if let Some(python) = python(path)? {
        python
    } else if has("go.mod") {
        go(path)?
    } else if has("Cargo.toml") {
        Recipe {
            kind: "Rust".into(),
            image: "rust:1-slim".into(),
            build: Some("cargo install --quiet --path . --root /opt/app --target-dir /tmp/target && rm -rf /tmp/target".into()),
            // Whatever its name is.
            start: shell("exec /opt/app/bin/*"),
            skip: vec!["target"],
            ..Default::default()
        }
    } else if has("config.ru") {
        Recipe {
            kind: "Ruby".into(),
            image: "ruby:3".into(),
            install: has("Gemfile").then(|| "bundle install --quiet".into()),
            lists: if read(path, "Gemfile").contains("path") { vec![] } else { vec!["Gemfile", "Gemfile.lock", ".ruby-version"] },
            start: shell(if has("Gemfile") { "exec bundle exec rackup -o 0.0.0.0 -p $PORT" } else { "exec rackup -o 0.0.0.0 -p $PORT" }),
            ..Default::default()
        }
    } else if has("index.php") || has("public/index.php") {
        let composer = "apt-get update -qq && apt-get install -yqq unzip git >/dev/null \
            && curl -fsSL https://getcomposer.org/download/latest-stable/composer.phar -o /usr/local/bin/composer \
            && COMPOSER_ALLOW_SUPERUSER=1 php /usr/local/bin/composer install --no-dev --no-interaction --quiet";
        Recipe {
            kind: "PHP".into(),
            image: "php:8-cli".into(),
            install: has("composer.json").then(|| composer.into()),
            start: shell(&format!("exec php -S 0.0.0.0:$PORT -t {}", if has("public/index.php") { "public" } else { "." })),
            skip: if has("composer.json") { vec!["vendor"] } else { vec![] },
            ..Default::default()
        }
    } else if has("index.html") {
        Recipe { kind: "a website".into(), image: node_image(None), start: words(&["node", "/fire/static.mjs", "."]), ..Default::default() }
    } else {
        // A Procfile or fire.toml may still say how to start it.
        Recipe::default()
    };
    let procfile = fs::read_to_string(path.join("Procfile")).unwrap_or_default();
    Ok(match procfile.lines().find_map(|line| line.trim().strip_prefix("web:")) {
        Some(command) => Recipe { start: shell(command.trim()), ..found },
        None => found,
    })
}

/// Checks that there is enough to go on, after the options had their say.
pub fn complete(recipe: &Recipe, path: &Path) -> Result<()> {
    if recipe.image.is_empty() {
        bail!(
            "can't tell what {} is. It can be a project in Node.js, Python, Go, Rust, PHP, Ruby or Deno, or a website with an \
             index.html. For anything else, add a Dockerfile, or a fire.toml with an image and a start command",
            path.display()
        );
    }
    ensure!(
        !recipe.start.is_empty(),
        "this looks like {}, but there is no command to start it. Add one to a file named fire.toml in {}, such as:\n  start = \"./run.sh\"",
        recipe.kind,
        path.display()
    );
    Ok(())
}

fn file(path: &Path) -> Result<Recipe> {
    let file = format!("/app/{}", path.file_name().unwrap_or_default().to_string_lossy());
    let (kind, image, start) = match path.extension().and_then(|end| end.to_str()) {
        Some("py") => ("Python", PYTHON.into(), words(&["python", "-u", "/fire/python.py", &file])),
        Some("js" | "mjs" | "cjs" | "ts" | "mts") => ("Node.js", node_image(None), words(&["node", "/fire/node.mjs", &file])),
        _ => bail!("{} is not a .py, .js or .ts file", path.display()),
    };
    Ok(Recipe { kind: kind.into(), image, start, ..Default::default() })
}

fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap_or_default()
}

const NODE: u32 = 22;

/// The image for a version as people write it, such as `20`, `v20.1`, `^20` or `>=18`.
fn node_image(version: Option<&str>) -> String {
    let text = version.unwrap_or("").trim();
    let digits: String = text.chars().skip_while(|c| !c.is_ascii_digit()).take_while(char::is_ascii_digit).collect();
    let wanted = digits.parse().unwrap_or(NODE);
    let at_least = text.starts_with('>') || text.contains("||");
    format!("node:{}-slim", if at_least { wanted.max(NODE) } else { wanted })
}

/// A JavaScript file with a handler, as for a single file.
fn is_handler(text: &str) -> bool {
    let exports = ["exports.handler", "export const handler", "export function handler", "export async function handler"];
    exports.iter().any(|part| text.contains(part)) && !text.contains(".listen(")
}

fn node(dir: &Path) -> Result<Recipe> {
    let package: Value = serde_json::from_str(&read(dir, "package.json")).context("package.json")?;
    let has = |name: &str| dir.join(name).is_file();
    let script = |name: &str| package["scripts"][name].as_str().filter(|script| !script.trim().is_empty());
    let uses = |name: &str| ["dependencies", "devDependencies"].iter().any(|list| package[list][name].is_string());
    let manager = package["packageManager"].as_str().unwrap_or("").split('@').next().unwrap_or("");

    let pinned = [read(dir, ".nvmrc"), read(dir, ".node-version")].into_iter().find(|text| text.contains(|c: char| c.is_ascii_digit()));
    let version = pinned.as_deref().or(package["engines"]["node"].as_str());
    let bun = has("bun.lock") || has("bun.lockb") || manager == "bun";
    // What is only needed to build is left out if nothing is built.
    let builds = script("build").is_some();
    let corepack = "corepack enable && COREPACK_ENABLE_DOWNLOAD_PROMPT=0";
    let (install, tool) = if bun {
        ("bun install".to_owned(), "bun")
    } else if has("pnpm-lock.yaml") || manager == "pnpm" {
        (format!("{corepack} pnpm install{}", if builds { "" } else { " --prod" }), "pnpm")
    } else if has("yarn.lock") || manager == "yarn" {
        (format!("{corepack} yarn install"), "yarn")
    } else {
        let command = if has("package-lock.json") || has("npm-shrinkwrap.json") { "npm ci" } else { "npm install" };
        (format!("{command} --no-audit --no-fund{}", if builds { "" } else { " --omit=dev" }), "npm")
    };

    // These start a server for developers, and the real result of the project is a website.
    let for_developers = |script: &str| {
        ["react-scripts start", "vite", "ng serve", "vue-cli-service serve", "parcel"].iter().any(|tool| {
            script.trim().starts_with(tool) && !script.contains("preview")
        })
    };
    let main = package["main"].as_str().into_iter().chain(["index.js", "index.mjs", "server.js", "app.js", "index.ts", "server.ts"]);
    let main = main.into_iter().find(|name| has(name));
    let start = if let Some(script) = script("start").filter(|script| !for_developers(script)) {
        let _ = script;
        words(&[tool, "run", "start"])
    } else if let Some(file) = main.filter(|_| !uses("vite") && !uses("react-scripts")) {
        if is_handler(&read(dir, file)) {
            words(&["node", "/fire/node.mjs", &format!("/app/{file}")])
        } else {
            words(&[if bun { "bun" } else { "node" }, file])
        }
    } else if builds {
        words(&[if bun { "bun" } else { "node" }, "/fire/static.mjs", "--app", "dist", "build", "out", "public"])
    } else {
        vec![]
    };
    let frameworks = [
        ("next", "Next.js"), ("nuxt", "Nuxt"), ("astro", "Astro"), ("@sveltejs/kit", "SvelteKit"), ("@remix-run/node", "Remix"),
        ("@angular/core", "Angular"), ("vite", "Vite"), ("react-scripts", "React"), ("express", "Express"), ("fastify", "Fastify"),
    ];
    let kind = frameworks.iter().find(|(package, _)| uses(package)).map_or(if bun { "Bun" } else { "Node.js" }, |(_, name)| name);
    let handler = start.iter().any(|word| word == "/fire/node.mjs");
    // These can do anything with the other files of the project.
    let scripts = ["preinstall", "install", "postinstall", "prepare"].iter().any(|name| script(name).is_some());
    let parts = scripts || uses("prisma") || uses("@prisma/client") || !package["workspaces"].is_null() || has("pnpm-workspace.yaml");
    let local = ["dependencies", "devDependencies"].iter().any(|list| {
        package[list].as_object().into_iter().flatten().any(|(_, version)| version.as_str().is_some_and(|version| version.starts_with(['.', '/']) || version.contains("file:") || version.contains("link:")))
    });
    let lists = if parts || local {
        vec![]
    } else {
        vec!["package.json", "package-lock.json", "npm-shrinkwrap.json", "pnpm-lock.yaml", "yarn.lock", "bun.lock", "bun.lockb", ".npmrc", ".yarnrc.yml", ".yarnrc"]
    };
    Ok(Recipe {
        kind: kind.into(),
        // A handler needs Node, also if its packages come from Bun.
        image: if bun && !handler { "oven/bun:1".into() } else { node_image(version) },
        install: Some(if bun && handler { "npm install --no-audit --no-fund".into() } else { install }),
        build: script("build").map(|_| format!("{tool} run build")),
        start,
        skip: vec!["node_modules", ".next", ".nuxt", ".svelte-kit"],
        lists,
    })
}

fn deno(dir: &Path) -> Result<Recipe> {
    let text = read(dir, "deno.json") + &read(dir, "deno.jsonc");
    let main = ["main.ts", "server.ts", "main.js", "mod.ts"].into_iter().find(|name| dir.join(name).is_file());
    let start = match main {
        _ if text.contains("\"start\"") => words(&["deno", "task", "start"]),
        Some(file) => words(&["deno", "run", "-A", file]),
        None => vec![],
    };
    let install = main.map(|file| format!("deno cache {file}"));
    Ok(Recipe { kind: "Deno".into(), image: "denoland/deno:latest".into(), install, start, ..Default::default() })
}

/// The name of a variable that holds an app, such as `app` in `app = FastAPI()`.
fn app_variable(text: &str, class: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        let name = name.split(':').next()?;
        let called = value.trim().rsplit('.').find(|part| part.starts_with(class)).is_some_and(|part| part[class.len()..].starts_with('('))
            || value.trim().starts_with(&format!("{class}("));
        let plain = !name.starts_with(char::is_whitespace) && name.trim().chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        (called && plain).then(|| name.trim().to_owned())
    })
}

fn python(dir: &Path) -> Result<Option<Recipe>> {
    let has = |name: &str| dir.join(name).is_file();
    let main = ["main.py", "app.py", "server.py", "index.py", "handler.py"].into_iter().find(|name| has(name));
    if main.is_none() && !["requirements.txt", "pyproject.toml", "Pipfile", "manage.py"].into_iter().any(has) {
        return Ok(None);
    }
    let pip = "pip install --quiet --no-cache-dir --root-user-action=ignore --disable-pip-version-check";
    let uv = format!("{pip} uv && uv");
    let mut install = if has("uv.lock") {
        Some(format!("{uv} export --quiet --frozen --no-dev --no-emit-project -o /tmp/packages.txt && uv pip install --quiet --system -r /tmp/packages.txt"))
    } else if has("poetry.lock") {
        Some(format!("{pip} poetry && POETRY_VIRTUALENVS_CREATE=false poetry install --only main --no-root --no-interaction"))
    } else if has("requirements.txt") {
        Some(format!("{pip} -r requirements.txt"))
    } else if has("Pipfile") {
        Some(format!("{pip} pipenv && pipenv install --system{}", if has("Pipfile.lock") { " --deploy" } else { " --skip-lock" }))
    } else if has("pyproject.toml") && read(dir, "pyproject.toml").contains("dependencies") {
        Some(format!("{uv} pip install --quiet --system -r pyproject.toml"))
    } else {
        None
    };
    // A server for the framework, which a project often doesn't list because its author starts it by hand.
    let mut server = |name: &str| {
        install = Some(install.take().map_or(String::new(), |install| install + " && ") + &format!("{pip} {name}"));
    };
    let text = main.map(|file| read(dir, file)).unwrap_or_default();
    let module = main.map(|file| file.trim_end_matches(".py")).unwrap_or("");
    let (kind, start) = if has("manage.py") {
        let folder = fs::read_dir(dir)?.flatten().find(|entry| entry.path().join("wsgi.py").is_file());
        server("gunicorn");
        let start = folder.map(|folder| {
            shell(&format!("exec gunicorn -b 0.0.0.0:$PORT {}.wsgi", folder.file_name().to_string_lossy()))
        });
        ("Django", start.unwrap_or_default())
    } else if let Some(app) = app_variable(&text, "FastAPI").or(app_variable(&text, "Starlette")) {
        server("uvicorn");
        ("FastAPI", shell(&format!("exec uvicorn --host 0.0.0.0 --port $PORT {module}:{app}")))
    } else if let Some(app) = app_variable(&text, "Flask") {
        server("gunicorn");
        ("Flask", shell(&format!("exec gunicorn -b 0.0.0.0:$PORT {module}:{app}")))
    } else if let (Some(file), true) = (main, text.lines().any(|line| line.starts_with("def handler("))) {
        ("Python", words(&["python", "-u", "/fire/python.py", &format!("/app/{file}")]))
    } else {
        ("Python", main.map(|file| words(&["python", "-u", file])).unwrap_or_default())
    };
    let version = read(dir, ".python-version");
    let version: Vec<&str> = version.trim().split('.').take(2).collect();
    let image = match version[..] {
        ["3", minor] if minor.parse::<u32>().is_ok() => format!("python:3.{minor}-slim"),
        _ => PYTHON.into(),
    };
    // A list can lead to other files.
    let other = read(dir, "requirements.txt").lines().any(|line| line.trim_start().starts_with(['-', '.', '/']) || line.contains("file:"))
        || (!has("requirements.txt") && read(dir, "pyproject.toml").contains("path"));
    let lists = if other { vec![] } else { vec!["requirements.txt", "pyproject.toml", "uv.lock", "poetry.lock", "Pipfile", "Pipfile.lock"] };
    Ok(Some(Recipe { kind: kind.into(), image, install, start, skip: vec![".venv", "venv", "__pycache__"], lists, ..Default::default() }))
}

fn go(dir: &Path) -> Result<Recipe> {
    let is_main = |dir: &Path| {
        let files = fs::read_dir(dir).into_iter().flatten().flatten().map(|file| file.path());
        files.filter(|file| file.extension().is_some_and(|end| end == "go") && !file.to_string_lossy().ends_with("_test.go"))
            .any(|file| fs::read_to_string(file).unwrap_or_default().lines().any(|line| line.trim() == "package main"))
    };
    let mut commands: Vec<_> = fs::read_dir(dir.join("cmd")).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
    commands.sort();
    let package = match commands.iter().find(|command| is_main(command)) {
        _ if is_main(dir) => ".".to_owned(),
        Some(command) => format!("./cmd/{}", command.file_name().unwrap_or_default().to_string_lossy()),
        None => bail!("there is no Go program in {}. It needs a file with `package main`, there or in cmd/NAME", dir.display()),
    };
    Ok(Recipe {
        kind: "Go".into(),
        image: "golang:1-alpine".into(),
        build: Some(format!("CGO_ENABLED=0 go build -ldflags='-s -w' -o /opt/app {package} && rm -rf /root/.cache/go-build")),
        start: words(&["/opt/app"]),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> Recipe {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("fire-project-{}-{number}", std::process::id()));
        for (name, text) in files {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let found = recipe(&dir).unwrap();
        fs::remove_dir_all(dir).unwrap();
        found
    }

    #[test]
    fn node_projects() {
        let plain = project(&[("package.json", r#"{"scripts":{"start":"node x.js"}}"#), ("package-lock.json", "")]);
        assert_eq!(plain.start, ["npm", "run", "start"]);
        assert_eq!((plain.install.as_deref(), plain.build), (Some("npm ci --no-audit --no-fund --omit=dev"), None));
        let next = project(&[("package.json", r#"{"scripts":{"start":"next start","build":"next build"},"dependencies":{"next":"1"},"engines":{"node":"20.x"}}"#), ("pnpm-lock.yaml", "")]);
        assert_eq!((next.kind.as_str(), next.image.as_str(), next.build.as_deref()), ("Next.js", "node:20-slim", Some("pnpm run build")));
        let vite = project(&[("package.json", r#"{"scripts":{"dev":"vite","build":"vite build"},"devDependencies":{"vite":"1"}}"#)]);
        assert_eq!(vite.start[1..4], ["/fire/static.mjs", "--app", "dist"]);
        let react = project(&[("package.json", r#"{"scripts":{"start":"react-scripts start","build":"react-scripts build"},"dependencies":{"react-scripts":"5"}}"#)]);
        assert_eq!(react.start[1], "/fire/static.mjs");
        let handler = project(&[("package.json", "{}"), ("index.mjs", "export const handler = () => 1")]);
        assert_eq!(handler.start, ["node", "/fire/node.mjs", "/app/index.mjs"]);
        assert_eq!(project(&[("package.json", "{}"), ("bun.lock", ""), ("index.ts", "")]).start, ["bun", "index.ts"]);
        assert_eq!(node_image(Some(">=18")), "node:22-slim");
        assert_eq!(node_image(Some("v24.1.0\n")), "node:24-slim");
    }

    #[test]
    fn python_projects() {
        let fast = project(&[("main.py", "from fastapi import FastAPI\napi = FastAPI(title='x')\n"), ("requirements.txt", "fastapi")]);
        assert!(fast.start[2].ends_with("main:api") && fast.install.unwrap().ends_with("uvicorn"));
        let flask = project(&[("app.py", "import flask\napp: flask.Flask = flask.Flask(__name__)\n"), (".python-version", "3.12.4\n")]);
        assert!(flask.start[2].ends_with("app:app"));
        assert_eq!(flask.image, "python:3.12-slim");
        let django = project(&[("manage.py", ""), ("shop/wsgi.py", ""), ("requirements.txt", "django")]);
        assert!(django.start[2].ends_with("shop.wsgi"));
        assert_eq!(project(&[("main.py", "def handler(event):\n    pass")]).start[2], "/fire/python.py");
        assert_eq!(project(&[("main.py", "print(1)")]).start, ["python", "-u", "main.py"]);
    }

    #[test]
    fn other_projects() {
        let go = project(&[("go.mod", ""), ("cmd/api/main.go", "package main\n"), ("lib.go", "package lib\n")]);
        assert!(go.build.unwrap().contains("./cmd/api"));
        let named = project(&[("index.html", ""), ("Procfile", "worker: x\nweb: ./run $PORT\n")]);
        assert_eq!(named.start, ["sh", "-c", "./run $PORT"]);
        assert!(complete(&project(&[("x", "")]), Path::new("x")).is_err());
    }
}
