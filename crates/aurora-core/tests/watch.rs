//! O modo watch (`aurora_core::watch`) rodando de verdade, com o bundle de
//! `AURORA_TEST_BUNDLE`, sobre cópias dos exemplos. Sem bundle, avisam e
//! passam (ver `common/mod.rs`).
//!
//! Cada teste roda o watch numa thread e lê por um canal só, em ordem, os
//! eventos do watch e o começo e o fim de cada passo das ferramentas, como
//! etiquetas: `run_started:2:soma.cmm`, `step_finished:Verilate:Exited(0)`.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aurora_core::flows::{self, FlowOptions, FlowRequest, Progress, WavePolicy};
use aurora_core::watch::{self, WatchEvent, WatchOptions, WatchSummary};
use aurora_core::{
    CancelToken, Control, Event, FileRole, Project, Simulator, Status, Step, Tool, Toolchain,
    history,
};
use camino::{Utf8Path, Utf8PathBuf};

/// O que chega pelo canal: um evento do watch ou um do [`Control`].
enum Seen {
    Watch(WatchEvent),
    Step(Event),
}

/// Um watch rodando numa thread. Ao sair de escopo, ele é parado.
struct Watching {
    seen: mpsc::Receiver<Seen>,
    /// Tudo o que chegou, para a mensagem de um teste que falha.
    log: Vec<String>,
    cancel: CancelToken,
    thread: Option<JoinHandle<aurora_core::Result<WatchSummary>>>,
}

fn start(
    toolchain: Toolchain,
    root: &Utf8Path,
    request: FlowRequest,
    options: WatchOptions,
) -> Watching {
    start_with(toolchain, root, request, options, None)
}

/// [`start`], na fila `queue` ([`watch::run_queued`]) quando há uma.
fn start_with(
    toolchain: Toolchain,
    root: &Utf8Path,
    request: FlowRequest,
    options: WatchOptions,
    queue: Option<Arc<Fila>>,
) -> Watching {
    let (send, seen) = mpsc::channel();
    let cancel = CancelToken::new();
    let steps = send.clone();
    let control = Control::new()
        .with_cancel(cancel.clone())
        .on_event(move |event| {
            if !matches!(event, Event::Output { .. }) {
                let _ = steps.send(Seen::Step(event.clone()));
            }
        });
    let root = root.to_owned();
    let thread = std::thread::spawn(move || {
        let events = move |event: WatchEvent| {
            let _ = send.send(Seen::Watch(event));
        };
        match queue {
            None => watch::run(&toolchain, &root, &request, &options, &events, &control),
            Some(queue) => watch::run_queued(
                || Ok::<_, aurora_core::AuroraError>(toolchain),
                &root,
                &request,
                &options,
                &events,
                &control,
                &*queue,
            ),
        }
    });
    Watching {
        seen,
        log: Vec::new(),
        cancel,
        thread: Some(thread),
    }
}

/// Uma fila de mentira para [`watch::run_queued`], que o teste comanda: a
/// vez vem logo, menos quando um pedido roda (`busy`), e `wanted` é o aviso
/// de que um pedido chegou, que a vez com a rodada lê.
#[derive(Default)]
struct Fila {
    busy: AtomicBool,
    wanted: Arc<AtomicBool>,
    /// Quantas vezes a fila deu.
    turns: AtomicU32,
}

impl watch::Queue for Fila {
    fn turn(
        &self,
        stop: &dyn Fn() -> bool,
        waiting: &mut dyn FnMut(),
    ) -> Option<Box<dyn watch::Turn + '_>> {
        if self.busy.load(Ordering::SeqCst) {
            waiting();
        }
        while self.busy.load(Ordering::SeqCst) {
            if stop() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.turns.fetch_add(1, Ordering::SeqCst);
        Some(Box::new(Vez(Arc::clone(&self.wanted))))
    }
}

struct Vez(Arc<AtomicBool>);

impl watch::Turn for Vez {
    fn wanted(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl Watching {
    /// Recebe até uma etiqueta que `wanted` aceite e devolve as recebidas
    /// até ela, inclusive. Sem ela em `secs` segundos, o teste falha com tudo
    /// o que chegou.
    fn until(&mut self, secs: u64, wanted: impl Fn(&str) -> bool) -> Vec<String> {
        let end = Instant::now() + Duration::from_secs(secs);
        let mut got = Vec::new();
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let Ok(seen) = self.seen.recv_timeout(left) else {
                panic!("{secs} s sem a etiqueta esperada; chegou: {:#?}", self.log);
            };
            let tag = tag(&seen);
            self.log.push(tag.clone());
            let found = wanted(&tag);
            got.push(tag);
            if found {
                return got;
            }
        }
    }

    /// O que chega em `ms` milissegundos.
    fn quiet(&mut self, ms: u64) -> Vec<String> {
        let end = Instant::now() + Duration::from_millis(ms);
        let mut got = Vec::new();
        while let Ok(seen) = self
            .seen
            .recv_timeout(end.saturating_duration_since(Instant::now()))
        {
            let tag = tag(&seen);
            self.log.push(tag.clone());
            got.push(tag);
        }
        got
    }

    /// Para o watch e devolve o resultado, com o que ainda não foi lido.
    fn stop(mut self) -> (aurora_core::Result<WatchSummary>, Vec<String>) {
        self.cancel.cancel();
        let result = self
            .thread
            .take()
            .unwrap()
            .join()
            .expect("a thread do watch não entrou em pânico");
        let rest = self.seen.try_iter().map(|seen| tag(&seen)).collect();
        (result, rest)
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn tag(seen: &Seen) -> String {
    match seen {
        Seen::Watch(event) => watch_tag(event),
        Seen::Step(event) => step_tag(event),
    }
}

fn watch_tag(event: &WatchEvent) -> String {
    match event {
        WatchEvent::Watching { inputs } => format!("watching:{}", inputs.len()),
        WatchEvent::Changed { paths } => format!("changed:{}", names(paths)),
        WatchEvent::RunStarted { run, trigger } => {
            format!("run_started:{run}:{}", names(trigger))
        }
        WatchEvent::Phase { run, phase } => format!("phase:{run}:{phase:?}"),
        WatchEvent::Built { run, result } => {
            format!("built:{run}:{}:{:?}", result.processor, result.status)
        }
        WatchEvent::Blocked { run, operation } => format!("blocked:{run}:{operation}"),
        WatchEvent::RunFinished { run, outcome } => {
            format!("run_finished:{run}:{:?}", outcome.status)
        }
        WatchEvent::RunCancelled { run } => format!("run_cancelled:{run}"),
        WatchEvent::RunError { run, error } => format!("run_error:{run}:{}", error.code),
        WatchEvent::Stopped { error } => {
            format!("stopped:{}", error.as_ref().map_or("", |e| e.code.as_str()))
        }
        other => format!("{other:?}"),
    }
}

fn step_tag(event: &Event) -> String {
    match event {
        Event::StepStarted { step, .. } => format!("step_started:{step:?}"),
        Event::StepFinished {
            step, termination, ..
        } => format!("step_finished:{step:?}:{termination:?}"),
        other => format!("{other:?}"),
    }
}

/// Os nomes dos arquivos, separados por vírgula.
fn names(paths: &[Utf8PathBuf]) -> String {
    paths
        .iter()
        .filter_map(|path| path.file_name())
        .collect::<Vec<_>>()
        .join(",")
}

/// Só o que vem do watch, sem o começo e o fim dos passos.
fn watch_only(tags: &[String]) -> Vec<&str> {
    tags.iter()
        .map(String::as_str)
        .filter(|tag| !tag.starts_with("step_"))
        .collect()
}

/// Grava `path` como um editor que trunca e depois escreve: o texto de
/// antes com mais uma linha.
fn save(path: &Utf8Path, line: &str) {
    let text = std::fs::read_to_string(path).unwrap();
    std::fs::write(path, "").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    std::fs::write(path, format!("{text}{line}\n")).unwrap();
}

fn build_soma() -> FlowRequest {
    FlowRequest::Build {
        processors: vec!["soma".into()],
    }
}

fn simulate_project(timeout_s: Option<u64>) -> FlowRequest {
    FlowRequest::Simulate {
        processor: None,
        testbench: None,
        simulator: Simulator::Icarus,
        fast: false,
        timeout_s,
        open_wave: false,
    }
}

/// O testbench do contador sem `$finish`: a simulação só para no prazo ou
/// no cancelamento.
const ENDLESS: &str = "`timescale 1ns/1ps
module contador_tb;
    reg clk = 0, rst = 1, en = 0;
    wire [3:0] q;

    contador dut (.clk(clk), .rst(rst), .en(en), .q(q));

    initial forever #10;
endmodule
";

/// O exemplo `contador` com o testbench sem fim.
fn endless_contador() -> (tempfile::TempDir, Utf8PathBuf) {
    let (guard, root) = common::example("contador");
    std::fs::write(root.join("rtl/contador_tb.v"), ENDLESS).unwrap();
    (guard, root)
}

#[test]
fn a_request_the_watch_cannot_run_fails_before_any_event() {
    let Some(toolchain) = common::toolchain() else {
        return;
    };
    let (_guard, root) = common::example("soma");
    let requests = [
        (
            FlowRequest::Build {
                processors: vec!["nao_existe".into()],
            },
            "processor_not_found",
        ),
        (
            FlowRequest::Simulate {
                processor: Some("soma".into()),
                testbench: None,
                simulator: Simulator::Icarus,
                fast: false,
                timeout_s: None,
                open_wave: true,
            },
            "invalid_parameter",
        ),
        (FlowRequest::Hierarchy { processor: None }, "unsupported"),
    ];
    for (request, code) in requests {
        let seen = Mutex::new(Vec::new());
        let events = |event: WatchEvent| seen.lock().unwrap().push(watch_tag(&event));
        let options = WatchOptions::new("aurora --watch");
        let error = watch::run(
            &toolchain,
            &root,
            &request,
            &options,
            &events,
            &Control::default(),
        )
        .unwrap_err();
        assert_eq!(error.code(), code, "{request:?}: {error}");
        assert!(seen.into_inner().unwrap().is_empty(), "{request:?}");
    }
}

#[test]
fn a_save_runs_the_build_again_once_and_records_no_report() {
    let Some(toolchain) = common::toolchain() else {
        return;
    };
    let (_guard, root) = common::example("soma");
    let mut watching = start(
        toolchain,
        &root,
        build_soma(),
        WatchOptions::new("aurora build -p soma --watch"),
    );
    // A primeira rodada roda ao começar.
    let first = watching.until(120, |t| t.starts_with("run_finished:1:"));
    assert_eq!(
        watch_only(&first),
        [
            "watching:2",
            "run_started:1:",
            "phase:1:Build",
            "built:1:soma:Succeeded",
            "run_finished:1:Succeeded",
        ],
        "{first:#?}"
    );
    assert!(
        first.contains(&"step_started:Compile".to_owned()),
        "{first:#?}"
    );
    // O que a rodada gerou (a pasta de saída, o `.spf` com o Verilog
    // registrado) não dispara outra.
    assert_eq!(watching.quiet(1500), Vec::<String>::new());

    // Truncar e escrever, a 100 ms um do outro, dá uma rodada só.
    save(&root.join("soma/soma.cmm"), "// gravado de novo");
    let second = watching.until(120, |t| t.starts_with("run_finished:2:"));
    let second: Vec<&str> = watch_only(&second)
        .into_iter()
        .filter(|t| !t.starts_with("changed:"))
        .collect();
    assert_eq!(
        second,
        [
            "run_started:2:soma.cmm",
            "phase:2:Build",
            "built:2:soma:Succeeded",
            "run_finished:2:Succeeded",
        ]
    );
    assert_eq!(watching.quiet(1500), Vec::<String>::new());

    // As rodadas do watch não gravam relatório.
    let project = Project::open(&root).unwrap();
    assert!(history::list(&project).unwrap().is_empty());

    let (result, rest) = watching.stop();
    assert_eq!(
        result.unwrap(),
        WatchSummary {
            runs: 2,
            last: Some(Status::Succeeded)
        }
    );
    assert_eq!(rest, ["stopped:"]);
}

#[test]
fn a_compile_error_fails_the_round_and_the_fix_runs_again() {
    let Some(toolchain) = common::toolchain() else {
        return;
    };
    let (_guard, root) = common::example("soma");
    let source = root.join("soma/soma.cmm");
    let good = std::fs::read_to_string(&source).unwrap();
    let mut watching = start(
        toolchain,
        &root,
        build_soma(),
        WatchOptions::new("aurora build -p soma --watch"),
    );
    watching.until(120, |t| t.starts_with("run_finished:1:"));

    // Como no exemplo `com_erro`: uma variável que não foi declarada.
    std::fs::write(&source, good.replace("acc + k;", "acc + total;")).unwrap();
    let broken = watching.until(120, |t| t.starts_with("run_finished:2:"));
    assert!(
        broken.contains(&"built:2:soma:Failed".to_owned()),
        "{broken:#?}"
    );
    assert_eq!(broken.last().unwrap(), "run_finished:2:Failed");

    std::fs::write(&source, &good).unwrap();
    let fixed = watching.until(120, |t| t.starts_with("run_finished:3:"));
    assert_eq!(
        fixed.last().unwrap(),
        "run_finished:3:Succeeded",
        "{fixed:#?}"
    );
    let (result, _) = watching.stop();
    assert_eq!(
        result.unwrap(),
        WatchSummary {
            runs: 3,
            last: Some(Status::Succeeded)
        }
    );
}

#[test]
fn a_save_during_the_simulation_cancels_it_and_starts_another_round() {
    let Some(toolchain) = common::toolchain_with(&[Tool::Iverilog, Tool::Vvp]) else {
        return;
    };
    let (_guard, root) = endless_contador();
    let mut options = WatchOptions::new("aurora sim --watch");
    // O prazo não chega: quem para a simulação é a gravação.
    options.run_timeout_s = Some(120);
    let mut watching = start(toolchain, &root, simulate_project(None), options);
    let started = watching.until(120, |t| t == "step_started:Simulate");
    assert_eq!(watch_only(&started)[0], "watching:3", "{started:#?}");

    save(
        &root.join("rtl/contador.v"),
        "// gravado durante a simulação",
    );
    let cancelled = watching.until(60, |t| t == "run_cancelled:1");
    assert!(
        cancelled.contains(&"step_finished:Simulate:Cancelled".to_owned()),
        "{cancelled:#?}"
    );
    assert!(
        cancelled.contains(&"changed:contador.v".to_owned()),
        "{cancelled:#?}"
    );
    let next = watching.until(60, |t| t.starts_with("run_started:2:"));
    assert_eq!(next.last().unwrap(), "run_started:2:contador.v");
    watching.until(60, |t| t == "step_started:Simulate");

    // Parar no meio da rodada a cancela, e o watch termina sem erro.
    let (result, rest) = watching.stop();
    assert_eq!(
        result.unwrap(),
        WatchSummary {
            runs: 2,
            last: None
        }
    );
    assert_eq!(
        watch_only(&rest),
        ["run_cancelled:2", "stopped:"],
        "{rest:#?}"
    );
}

#[test]
fn a_simulation_without_finish_ends_at_the_round_deadline() {
    let Some(toolchain) = common::toolchain_with(&[Tool::Iverilog, Tool::Vvp]) else {
        return;
    };
    let (_guard, root) = endless_contador();
    let mut options = WatchOptions::new("aurora sim --watch");
    options.run_timeout_s = Some(2);
    let mut watching = start(toolchain, &root, simulate_project(None), options);
    let first = watching.until(120, |t| t.starts_with("run_finished:1:"));
    assert_eq!(
        first.last().unwrap(),
        "run_finished:1:TimedOut",
        "{first:#?}"
    );
    assert!(
        first.contains(&"step_finished:Simulate:TimedOut".to_owned()),
        "{first:#?}"
    );
    let (result, _) = watching.stop();
    assert_eq!(
        result.unwrap(),
        WatchSummary {
            runs: 1,
            last: Some(Status::TimedOut)
        }
    );
}

#[test]
fn a_round_waits_while_another_operation_holds_the_project() {
    let Some(toolchain) = common::toolchain_with(&[Tool::Iverilog, Tool::Vvp]) else {
        return;
    };
    let (_guard, root) = endless_contador();

    // Outra simulação do projeto, que segura a trava até o prazo dela.
    let (started, wait) = mpsc::channel();
    let other = {
        let (toolchain, root) = (toolchain.clone(), root.clone());
        std::thread::spawn(move || {
            let mut project = Project::open(&root).unwrap();
            let control = Control::new().on_event(move |event| {
                if matches!(
                    event,
                    Event::StepStarted {
                        step: Step::Simulate,
                        ..
                    }
                ) {
                    let _ = started.send(());
                }
            });
            let mut options = FlowOptions::new("aurora sim");
            options.wave = WavePolicy::None;
            options.report = Some(false);
            flows::run(
                &toolchain,
                &mut project,
                &simulate_project(Some(4)),
                &options,
                &|_: Progress<'_>| {},
                &control,
            )
        })
    };
    wait.recv_timeout(Duration::from_secs(120))
        .expect("a outra simulação começou");

    let mut options = WatchOptions::new("aurora sim --watch");
    options.run_timeout_s = Some(2);
    let mut watching = start(toolchain, &root, simulate_project(None), options);
    let first = watching.until(120, |t| t.starts_with("run_finished:1:"));
    // A fase vem uma vez, mesmo com a rodada recomeçando a cada segundo.
    assert_eq!(
        watch_only(&first),
        [
            "watching:3",
            "run_started:1:",
            "phase:1:Simulate",
            "blocked:1:contador",
            "run_finished:1:TimedOut",
        ],
        "{first:#?}"
    );
    let other = other.join().unwrap().unwrap();
    assert_eq!(other.status, Status::TimedOut);
}

#[test]
fn a_request_in_the_queue_takes_the_turn_and_the_round_runs_again_after_it() {
    let Some(toolchain) = common::toolchain_with(&[Tool::Iverilog, Tool::Vvp]) else {
        return;
    };
    let (_guard, root) = endless_contador();
    let queue = Arc::new(Fila::default());
    // Um pedido roda quando o watch começa: a primeira rodada espera a vez.
    queue.busy.store(true, Ordering::SeqCst);
    let mut options = WatchOptions::new("aurora sim --watch");
    options.run_timeout_s = Some(3);
    let mut watching = start_with(
        toolchain,
        &root,
        simulate_project(None),
        options,
        Some(Arc::clone(&queue)),
    );
    let first = watching.until(60, |t| t.starts_with("blocked:"));
    assert_eq!(
        watch_only(&first),
        ["watching:3", "run_started:1:", "blocked:1:contador"],
        "{first:#?}"
    );
    let idle = watching.quiet(300);
    assert!(idle.is_empty(), "a rodada não começa sem a vez: {idle:#?}");

    // O pedido acaba, e a rodada roda.
    queue.busy.store(false, Ordering::SeqCst);
    watching.until(120, |t| t == "step_started:Simulate");

    // Outro pedido chega com a rodada simulando: ela para e espera a vez de
    // novo, sem outro aviso.
    queue.busy.store(true, Ordering::SeqCst);
    queue.wanted.store(true, Ordering::SeqCst);
    let stopped = watching.until(60, |t| t == "step_finished:Simulate:Cancelled");
    assert!(
        watch_only(&stopped).is_empty(),
        "a rodada não acaba: {stopped:#?}"
    );
    let idle = watching.quiet(300);
    assert!(idle.is_empty(), "a rodada espera a vez: {idle:#?}");

    // Ele acaba, e a mesma rodada roda de novo, sem repetir a fase, até o
    // prazo.
    queue.wanted.store(false, Ordering::SeqCst);
    queue.busy.store(false, Ordering::SeqCst);
    let again = watching.until(120, |t| t.starts_with("run_finished:"));
    assert_eq!(
        watch_only(&again),
        ["run_finished:1:TimedOut"],
        "{again:#?}"
    );
    assert!(
        again.contains(&"step_started:Simulate".to_owned()),
        "{again:#?}"
    );
    let (result, _) = watching.stop();
    assert_eq!(
        result.unwrap(),
        WatchSummary {
            runs: 1,
            last: Some(Status::TimedOut)
        }
    );
    assert_eq!(queue.turns.load(Ordering::SeqCst), 2);
}

#[test]
fn a_file_added_to_the_project_is_watched_after_the_round_it_triggers() {
    let Some(toolchain) = common::toolchain_with(&[Tool::Iverilog, Tool::Vvp]) else {
        return;
    };
    let (_guard, root) = common::example("contador");
    let mut watching = start(
        toolchain,
        &root,
        simulate_project(None),
        WatchOptions::new("aurora sim --watch"),
    );
    let first = watching.until(120, |t| t.starts_with("run_finished:1:"));
    assert_eq!(
        watch_only(&first),
        [
            "watching:3",
            "run_started:1:",
            "phase:1:Simulate",
            "run_finished:1:Succeeded",
        ],
        "{first:#?}"
    );

    // Registrar um arquivo grava o `.spf`: rodada nova, e depois dela o
    // arquivo entra na lista.
    let mut project = Project::open(&root).unwrap();
    project
        .add_file(
            FileRole::Synthesizable,
            "rtl/extra.v",
            Some("module extra; endmodule\n"),
        )
        .unwrap();
    drop(project);
    let second = watching.until(120, |t| t.starts_with("watching:"));
    assert_eq!(
        watch_only(&second),
        [
            "changed:contador.spf",
            "run_started:2:contador.spf",
            "phase:2:Simulate",
            "run_finished:2:Succeeded",
            "watching:4",
        ],
        "{second:#?}"
    );

    save(&root.join("rtl/extra.v"), "// gravado");
    let third = watching.until(120, |t| t.starts_with("run_finished:3:"));
    assert!(
        third.contains(&"run_started:3:extra.v".to_owned()),
        "{third:#?}"
    );
    assert_eq!(third.last().unwrap(), "run_finished:3:Succeeded");
}

#[test]
fn a_save_during_the_model_build_lets_it_finish_and_skips_the_run() {
    let Some(toolchain) = common::toolchain_with(&[Tool::Verilator]) else {
        return;
    };
    let (_guard, root) = common::example("soma");
    let request = FlowRequest::Simulate {
        processor: Some("soma".into()),
        testbench: None,
        simulator: Simulator::Verilator,
        fast: true,
        timeout_s: None,
        open_wave: false,
    };
    let mut watching = start(
        toolchain,
        &root,
        request,
        WatchOptions::new("aurora sim -p soma --fast --watch"),
    );
    watching.until(300, |t| t == "step_started:Verilate");
    save(
        &root.join("soma/soma.cmm"),
        "// gravado durante a compilação do modelo",
    );
    let first = watching.until(900, |t| t == "run_cancelled:1");
    assert!(
        first.contains(&"step_finished:Verilate:Exited(0)".to_owned()),
        "a compilação do modelo vai até o fim: {first:#?}"
    );
    assert!(
        !first.iter().any(|t| t == "step_started:Simulate"),
        "a execução não começa: {first:#?}"
    );
    let second = watching.until(900, |t| t.starts_with("run_finished:2:"));
    assert!(
        second.contains(&"run_started:2:soma.cmm".to_owned()),
        "{second:#?}"
    );
    assert_eq!(
        second.last().unwrap(),
        "run_finished:2:Succeeded",
        "{:#?}",
        watching.log
    );
    let (result, _) = watching.stop();
    assert_eq!(
        result.unwrap(),
        WatchSummary {
            runs: 2,
            last: Some(Status::Succeeded)
        }
    );
}

#[test]
fn the_watch_stops_with_the_error_when_the_project_is_gone() {
    let Some(toolchain) = common::toolchain() else {
        return;
    };
    let (_guard, root) = common::example("soma");
    let mut watching = start(
        toolchain,
        &root,
        build_soma(),
        WatchOptions::new("aurora build -p soma --watch"),
    );
    watching.until(120, |t| t.starts_with("run_finished:1:"));
    std::fs::remove_file(root.join("soma.spf")).unwrap();
    let end = watching.until(60, |t| t.starts_with("stopped:"));
    let end = watch_only(&end);
    assert_eq!(end.len(), 4, "{end:#?}");
    assert_eq!(end[..2], ["changed:soma.spf", "run_started:2:soma.spf"]);
    let code = end[2]
        .strip_prefix("run_error:2:")
        .expect("a rodada falhou");
    assert_eq!(end[3], format!("stopped:{code}"));
    let (result, _) = watching.stop();
    assert_eq!(result.unwrap_err().code(), code);
}
