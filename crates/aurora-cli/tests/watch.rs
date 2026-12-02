//! O `--watch` de `build`, `check` e `sim` de ponta a ponta: o `aurora` num
//! processo próprio, lido linha a linha, enquanto o teste grava os arquivos
//! do projeto. As regras do watch (o que vigia, quando cancela) são testadas
//! no core (`crates/aurora-core/tests/watch.rs`); aqui, o texto, o
//! `--events` e o fim do comando.
//!
//! Os testes que rodam ferramentas precisam do bundle em
//! `AURORA_TEST_BUNDLE`, como os de `cli.rs`; sem ele, avisam e passam.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use camino::{Utf8Path, Utf8PathBuf};
use predicates::prelude::*;
use serde_json::Value;

/// `aurora` sem nenhuma configuração herdada do ambiente de quem roda o teste.
fn aurora(dir: &Utf8Path) -> Command {
    let mut cmd = Command::cargo_bin("aurora").unwrap();
    cmd.env_remove("AURORA_TOOLCHAIN")
        .env_remove("AURORA_COMPILER")
        .env_remove("AURORA_TEST_BUNDLE")
        .env("NO_COLOR", "1")
        .current_dir(dir);
    cmd
}

fn tempdir() -> (tempfile::TempDir, Utf8PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = Utf8PathBuf::from_path_buf(dunce::canonicalize(dir.path()).unwrap()).unwrap();
    (dir, path)
}

/// Um projeto de `examples/` numa pasta temporária, sem `.aurora8/` e sem a
/// pasta de saída dos processadores.
fn example(name: &str) -> (tempfile::TempDir, Utf8PathBuf) {
    let (guard, dir) = tempdir();
    let from = Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples")
        .join(name);
    let root = dir.join(name);
    copy_tree(&from, &root, 0);
    (guard, root)
}

fn copy_tree(from: &Utf8Path, to: &Utf8Path, depth: usize) {
    std::fs::create_dir_all(to).unwrap();
    for entry in from.read_dir_utf8().unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let output_folder = depth == 1 && from.file_name() == Some(name);
        if name == ".aurora8" || output_folder {
            continue;
        }
        let target = to.join(name);
        if entry.file_type().unwrap().is_dir() {
            copy_tree(entry.path(), &target, depth + 1);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn bundle() -> Option<String> {
    let value = std::env::var("AURORA_TEST_BUNDLE").ok();
    if value.is_none() {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI sem AURORA_TEST_BUNDLE"
        );
        eprintln!("PULADO: defina AURORA_TEST_BUNDLE");
    }
    value
}

/// Falha com cada divergência entre `value` e `docs/schema/<schema>.json`.
fn conforms(schema: &str, value: &Value) {
    let path = Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/schema")
        .join(format!("{schema}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let validator = jsonschema::validator_for(&serde_json::from_str(&text).unwrap()).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(value)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "a linha não confere com {schema}.json:\n{}\n\n{value:#}",
        errors.join("\n")
    );
}

/// Acrescenta `line` ao fim de `path`, como um editor que grava.
fn append(path: &Utf8Path, line: &str) {
    let text = std::fs::read_to_string(path).unwrap();
    std::fs::write(path, format!("{text}\n{line}\n")).unwrap();
}

/// Troca `from` por `to` em `path`.
fn replace(path: &Utf8Path, from: &str, to: &str) {
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{path} não tem {from:?}");
    std::fs::write(path, text.replace(from, to)).unwrap();
}

/// Um `aurora ... --watch` rodando, com o stdout lido linha a linha.
struct Watching {
    child: Child,
    lines: Receiver<String>,
    stderr: Option<std::thread::JoinHandle<String>>,
    /// Tudo o que saiu até agora, para a mensagem de uma falha.
    seen: Vec<String>,
}

impl Watching {
    fn start(root: &Utf8Path, bundle: &str, args: &[&str]) -> Watching {
        let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("aurora"))
            .args(args)
            .current_dir(root)
            .env("AURORA_TOOLCHAIN", bundle)
            .env_remove("AURORA_COMPILER")
            .env_remove("AURORA_TEST_BUNDLE")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (send, lines) = mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let mut stderr = child.stderr.take().unwrap();
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        Watching {
            child,
            lines,
            stderr: Some(stderr),
            seen: Vec::new(),
        }
    }

    /// As linhas até a primeira que satisfaz `wanted`, inclusive.
    fn until(&mut self, secs: u64, wanted: impl Fn(&str) -> bool) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut got = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    self.seen.push(line.clone());
                    let done = wanted(&line);
                    got.push(line);
                    if done {
                        return got;
                    }
                }
                Err(_) => panic!(
                    "a linha esperada não veio em {secs} s; até aqui:\n{}",
                    self.seen.join("\n")
                ),
            }
        }
    }

    /// Os eventos do `--events` até o primeiro do tipo `event`, inclusive.
    fn until_event(&mut self, secs: u64, event: &str, run: Option<u64>) -> Vec<Value> {
        self.until(secs, |line| {
            let value: Value = serde_json::from_str(line).unwrap_or_default();
            value["event"] == event && run.is_none_or(|run| value["run"] == run)
        })
        .iter()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
        .collect()
    }

    /// Espera o `aurora` sair: o código, o resto do stdout e o stderr.
    fn wait(mut self, secs: u64) -> (Option<i32>, Vec<String>, String) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "o aurora não saiu em {secs} s; até aqui:\n{}",
                self.seen.join("\n")
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        let rest: Vec<String> = self.lines.iter().collect();
        let stderr = self.stderr.take().unwrap().join().unwrap_or_default();
        (status.code(), rest, stderr)
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        // Um teste que falhou não deixa o aurora vigiando.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Os relatórios gravados no projeto.
fn reports(root: &Utf8Path) -> Vec<String> {
    let dir = root.join(".aurora8/reports");
    let Ok(entries) = dir.read_dir_utf8() else {
        return Vec::new();
    };
    entries
        .map(|e| e.unwrap().file_name().to_owned())
        .filter(|name| name.starts_with("run-"))
        .collect()
}

#[test]
fn watch_options_that_cannot_work_are_refused() {
    let (_guard, dir) = tempdir();
    aurora(&dir).args(["new", "demo"]).assert().success();
    let root = dir.join("demo");

    // --json: não há um resultado único.
    let out = aurora(&root)
        .args(["--json", "sim", "--watch"])
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    let error: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(error["error"]["code"], "cli", "{error}");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--events"),
        "{error}"
    );

    // A onda abriria uma janela a cada gravação.
    aurora(&root)
        .args(["sim", "--watch", "--open"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("cannot be used with"));
    // --report só vale com --watch, e não com --no-report.
    aurora(&root)
        .args(["check", "--report"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--watch"));
    aurora(&root)
        .args(["build", "--watch", "--report", "--no-report"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("cannot be used with"));
}

/// `--events`: cada linha confere com `watch-events.json`, uma gravação
/// roda de novo, as rodadas não gravam relatório, e o projeto apagado
/// termina o comando com o erro na última linha.
#[test]
fn events_run_again_on_a_save_and_end_with_the_error_when_the_project_is_gone() {
    let Some(bundle) = bundle() else {
        return;
    };
    let (_guard, root) = example("contador");
    let mut watch = Watching::start(&root, &bundle, &["--events", "sim", "--watch"]);

    let first = watch.until_event(60, "run_finished", Some(1));
    let events: Vec<&str> = first.iter().filter_map(|e| e["event"].as_str()).collect();
    assert_eq!(
        events,
        [
            "watching",
            "run_started",
            "phase",
            "step_started",
            "step_finished",
            "step_started",
            "step_finished",
            "run_finished"
        ],
        "{first:#?}"
    );
    let inputs: Vec<&str> = first[0]["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| Utf8Path::new(p.as_str().unwrap()).file_name().unwrap())
        .collect();
    assert_eq!(inputs, ["contador.spf", "contador.v", "contador_tb.v"]);
    assert_eq!(first[1]["trigger"], serde_json::json!([]));
    assert_eq!(first[2]["phase"], "simulate");
    let outcome = &first.last().unwrap()["outcome"];
    assert_eq!(outcome["status"], "succeeded", "{outcome:#}");
    assert_eq!(outcome["command"], "aurora --events sim --watch");

    append(&root.join("rtl/contador.v"), "// gravado");
    let second = watch.until_event(60, "run_finished", Some(2));
    let started = second.iter().find(|e| e["event"] == "run_started").unwrap();
    assert_eq!(started["run"], 2);
    assert!(
        started["trigger"][0]
            .as_str()
            .unwrap()
            .ends_with("contador.v"),
        "{started}"
    );
    assert_eq!(second.last().unwrap()["outcome"]["status"], "succeeded");
    assert!(reports(&root).is_empty(), "{:?}", reports(&root));

    std::fs::remove_file(root.join("contador.spf")).unwrap();
    let (code, rest, stderr) = watch.wait(60);
    assert_eq!(code, Some(2), "{stderr}");
    let rest: Vec<Value> = rest
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let tail: Vec<&str> = rest
        .iter()
        .rev()
        .take(3)
        .rev()
        .filter_map(|e| e["event"].as_str())
        .collect();
    assert_eq!(tail, ["run_error", "stopped", "result"], "{rest:#?}");
    let code = &rest.last().unwrap()["result"]["error"]["code"];
    assert!(code.is_string(), "{rest:#?}");
    assert_eq!(&rest[rest.len() - 2]["error"]["code"], code);

    for line in first.iter().chain(&second).chain(&rest) {
        conforms("watch-events", line);
    }
}

/// Em texto: o cabeçalho, um bloco por rodada com a fase e o resultado, as
/// mensagens de uma falha, e a frase do fim quando o projeto some.
#[test]
fn text_shows_one_block_per_run_with_the_failure() {
    let Some(bundle) = bundle() else {
        return;
    };
    let (_guard, root) = example("contador");
    let mut watch = Watching::start(&root, &bundle, &["sim", "--watch"]);

    let first = watch.until(60, |line| line.contains("PASS")).join("\n");
    assert!(
        first.starts_with("Watching 3 files. Ctrl+C to stop."),
        "{first}"
    );
    assert!(first.contains("Run 1\n"), "{first}");
    assert!(
        first.contains("  Simulation of contador_tb (Icarus): finished in"),
        "{first}"
    );

    let source = root.join("rtl/contador.v");
    replace(&source, "endmodule", "endmodul");
    let failed = watch.until(60, |line| line.contains("FAIL")).join("\n");
    assert!(failed.contains("Run 2: "), "{failed}");
    assert!(failed.contains("contador.v changed"), "{failed}");
    assert!(failed.contains("failed after"), "{failed}");
    assert!(failed.contains(": error: "), "{failed}");

    replace(&source, "endmodul", "endmodule");
    let fixed = watch.until(60, |line| line.contains("PASS")).join("\n");
    assert!(fixed.contains("Run 3: "), "{fixed}");

    std::fs::remove_file(root.join("contador.spf")).unwrap();
    let (code, rest, stderr) = watch.wait(60);
    assert_eq!(code, Some(2), "{}\n{stderr}", rest.join("\n"));
    assert!(
        rest.iter().any(|line| line.contains("Error: ")),
        "{}",
        rest.join("\n")
    );
    assert!(
        stderr.contains("The watch stopped: contador.spf is gone"),
        "{stderr}"
    );
}

/// `build --watch` de um processador: o build em uma linha, o erro de
/// compilação com o arquivo e a linha, e o build de novo depois do conserto.
#[test]
fn build_watch_shows_the_compile_error_and_builds_again() {
    let Some(bundle) = bundle() else {
        return;
    };
    let (_guard, root) = example("soma");
    let mut watch = Watching::start(&root, &bundle, &["build", "--watch", "-p", "soma"]);

    let first = watch.until(60, |line| line.contains("PASS")).join("\n");
    assert!(first.contains("  Build of soma (C±, "), "{first}");

    let source = root.join("soma/soma.cmm");
    replace(&source, "acc + k;", "acc + total;");
    let failed = watch.until(60, |line| line.contains("FAIL")).join("\n");
    assert!(failed.contains("soma.cmm changed"), "{failed}");
    assert!(failed.contains("soma.cmm:"), "{failed}");

    replace(&source, "acc + total;", "acc + k;");
    watch.until(60, |line| line.contains("PASS"));
    assert!(reports(&root).is_empty(), "{:?}", reports(&root));
}

/// O Ctrl+C encerra o watch como qualquer comando, com 130, e o `--events`
/// termina com o resumo.
#[cfg(unix)]
#[test]
fn interrupt_ends_the_watch_with_the_summary() {
    let Some(bundle) = bundle() else {
        return;
    };
    let (_guard, root) = example("contador");
    let mut watch = Watching::start(&root, &bundle, &["--events", "sim", "--watch"]);
    watch.until_event(60, "run_finished", Some(1));

    let pid = watch.child.id().to_string();
    let sent = std::process::Command::new("/bin/kill")
        .args(["-INT", &pid])
        .status()
        .unwrap();
    assert!(sent.success());

    let (code, rest, stderr) = watch.wait(30);
    assert_eq!(code, Some(130), "{stderr}");
    let rest: Vec<Value> = rest
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let last = rest.last().unwrap();
    assert_eq!(
        last["result"],
        serde_json::json!({"runs": 1, "last": "succeeded"}),
        "{rest:#?}"
    );
    assert_eq!(rest[rest.len() - 2]["event"], "stopped");
    assert_eq!(rest[rest.len() - 2]["error"], Value::Null);
}
