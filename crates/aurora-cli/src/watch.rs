//! O `--watch` de `build`, `check` e `sim`: o [`aurora_core::watch`] no
//! terminal. O comando roda ao começar e de novo a cada gravação dos arquivos
//! que ele lê, até o Ctrl+C. As rodadas não gravam relatório; com
//! `--report`, gravam.
//!
//! Em texto, um cabeçalho com quantos arquivos são vigiados e um bloco por
//! rodada: a hora, o que mudou, uma linha por fase com o tempo e o resultado.
//! A saída das ferramentas não passa enquanto roda, como na simulação rápida
//! calada da AURORA IDE (com -v, passa); da simulação que falha aparecem as
//! últimas linhas que ela escreveu. Com `--events`, cada [`WatchEvent`] numa
//! linha JSON, no meio dos eventos das ferramentas, e na última o
//! [`WatchSummary`](aurora_core::watch::WatchSummary). Com `--json`, não
//! roda: não há um resultado único.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use anstream::println;
use anyhow::bail;
use aurora_core::flows::{FlowOutcome, FlowRequest, PortValues};
use aurora_core::watch::{self, WatchEvent, WatchOptions};
use aurora_core::{
    BuildResult, CancelToken, CheckResult, Control, Diagnostic, ErrorInfo, Project, Severity,
    SimulationResult, Status, Step, StepReport,
};
use camino::{Utf8Path, Utf8PathBuf};

use crate::commands::{command_line, from_shell};
use crate::output::{self, BOLD, DIM, ERROR, OK, Output, WARNING, paint};
use crate::{Cli, WatchFlag};

/// Quantas linhas, no máximo, a etapa que falhou mostra: as últimas, onde
/// ficam o erro e o `$finish`. As mesmas 200 da AURORA IDE.
const FAILURE_LINES: usize = 200;

/// Quantos arquivos o título de uma rodada nomeia; o resto é contado.
const NAMED_FILES: usize = 3;

/// Roda `request` no modo watch, no projeto `project`, até o Ctrl+C (o
/// `control` cancelado). Só volta antes disso com erro: um pedido que o
/// watch não roda, ou o projeto que sumiu.
pub(crate) fn run(
    cli: &Cli,
    project: Project,
    request: &FlowRequest,
    flag: &WatchFlag,
    out: &Output,
    control: &Control,
) -> anyhow::Result<bool> {
    if !out.is_text() && !out.is_events() {
        bail!(
            "--watch has no JSON output, because there is no single result; use --events for one JSON line per event"
        );
    }
    let toolchain = cli.toolchain.resolve()?;
    let verbose = cli.verbose > 0;
    let mut options = WatchOptions::new(command_line());
    options.report = Some(flag.report);
    // Com -v, a saída das ferramentas passa enquanto roda, como fora do watch.
    options.output = verbose;
    let spf = project.spf_path().to_owned();
    let root = project.root().to_owned();
    // O watch abre o projeto a cada rodada e o solta entre elas.
    drop(project);

    if out.is_events() {
        let summary = watch::run(
            &toolchain,
            &spf,
            request,
            &options,
            &|event| {
                if let Ok(line) = serde_json::to_string(&event) {
                    println!("{line}");
                }
            },
            control,
        )?;
        out.json(&summary)?;
        return Ok(true);
    }

    // Os valores que cabem na linha de cada porta; o resto fica no arquivo.
    options.port_values_limit = Some(output::SHOWN_VALUES);
    let view = Mutex::new(TextView::new(
        root,
        request,
        &options,
        verbose,
        control.cancel_token().clone(),
    ));
    let result = watch::run(
        &toolchain,
        &spf,
        request,
        &options,
        &|event| lock(&view).on(event),
        control,
    );
    let view = view.into_inner().unwrap_or_else(PoisonError::into_inner);
    match result {
        Ok(summary) => {
            let runs = match summary.runs {
                1 => "1 run".to_owned(),
                n => format!("{n} runs"),
            };
            println!();
            println!("{}", paint(DIM, format!("Watch stopped after {runs}")));
            Ok(true)
        }
        // O erro já saiu no bloco da rodada que o achou.
        Err(_) if view.gone => bail!("The watch stopped: {} is gone", from_shell(&spf)),
        Err(error) => Err(error.into()),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// O fluxo que o watch roda, para o texto.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Build,
    Check,
    Simulate,
}

/// O texto do watch: o que ele lembra entre um evento e outro.
struct TextView {
    root: Utf8PathBuf,
    flow: Flow,
    /// O nome da fase principal, para quando ela não roda.
    main: &'static str,
    /// `--lint`, para o título da verificação.
    lint: bool,
    /// O prazo da simulação de cada rodada, para a frase do tempo estourado.
    limit_ms: Option<u64>,
    verbose: bool,
    /// O Ctrl+C, que separa a rodada cancelada por ele da cancelada por uma
    /// gravação.
    cancel: CancelToken,
    /// Quantos arquivos o último `watching` contou; nenhum antes do
    /// primeiro.
    watching: Option<usize>,
    /// Quando começou a rodada em andamento.
    started: Option<Instant>,
    /// O watch parou porque o projeto sumiu.
    gone: bool,
}

impl TextView {
    fn new(
        root: Utf8PathBuf,
        request: &FlowRequest,
        options: &WatchOptions,
        verbose: bool,
        cancel: CancelToken,
    ) -> Self {
        let (flow, main, lint, timeout_s) = match request {
            FlowRequest::Simulate {
                fast, timeout_s, ..
            } => (
                Flow::Simulate,
                if *fast {
                    "Fast simulation"
                } else {
                    "Simulation"
                },
                false,
                timeout_s.or(options.run_timeout_s),
            ),
            FlowRequest::Check { lint, .. } => (Flow::Check, "Check", *lint, None),
            _ => (Flow::Build, "Build", false, None),
        };
        TextView {
            root,
            flow,
            main,
            lint,
            limit_ms: timeout_s.map(|s| s.saturating_mul(1000)),
            verbose,
            cancel,
            watching: None,
            started: None,
            gone: false,
        }
    }

    fn on(&mut self, event: WatchEvent) {
        match event {
            WatchEvent::Watching { inputs } => self.watching(&inputs),
            WatchEvent::RunStarted { run, trigger } => self.run_started(run, &trigger),
            WatchEvent::Built { result, .. } => self.build(&result),
            WatchEvent::Blocked { operation, .. } => println!(
                "  {}",
                paint(
                    WARNING,
                    format!("Waiting for another AURORA operation on {operation} to finish")
                )
            ),
            WatchEvent::RunFinished { outcome, .. } => self.finished(&outcome),
            WatchEvent::RunCancelled { .. } => self.cancelled(),
            WatchEvent::RunError { error, .. } => self.error(&error),
            WatchEvent::Stopped { error } => self.gone = error.is_some(),
            // `changed` e `phase`: o título da rodada diz o que mudou, e a
            // barra de progresso, o que está rodando.
            _ => {}
        }
    }

    /// O cabeçalho, na primeira vez; depois, a lista nova.
    fn watching(&mut self, inputs: &[Utf8PathBuf]) {
        let count = match inputs.len() {
            1 => "1 file".to_owned(),
            n => format!("{n} files"),
        };
        if self.watching.is_none() {
            println!("Watching {count}. {}", paint(DIM, "Ctrl+C to stop."));
        } else {
            println!("Now watching {count}");
        }
        if self.verbose {
            for input in inputs {
                println!("  {}", paint(DIM, output::relative(input, &self.root)));
            }
        }
        self.watching = Some(inputs.len());
    }

    /// O título da rodada: a hora, o número e o que mudou.
    fn run_started(&mut self, run: u32, trigger: &[Utf8PathBuf]) {
        self.started = Some(Instant::now());
        let changed = if trigger.is_empty() {
            String::new()
        } else {
            format!(": {} changed", files(trigger, &self.root))
        };
        println!();
        println!(
            "{} {}{changed}",
            paint(DIM, chrono::Local::now().format("%H:%M:%S")),
            paint(BOLD, format!("Run {run}"))
        );
    }

    fn build(&self, result: &BuildResult) {
        self.phase(
            &Phase {
                title: format!("Build of {}", result.processor),
                detail: output::build_detail(result),
                status: result.status,
                failed_step: result.failed_step,
                steps: &result.steps,
                duration_ms: result.duration_ms,
                limit_ms: None,
            },
            &result.diagnostics,
        );
    }

    fn check(&self, result: &CheckResult) {
        let (title, detail) = output::check_heading(result, self.lint);
        self.phase(
            &Phase {
                title,
                detail,
                status: result.status,
                failed_step: result.failed_step,
                steps: &result.steps,
                duration_ms: result.duration_ms,
                limit_ms: None,
            },
            &result.diagnostics,
        );
    }

    /// A simulação, os valores das portas (com processador), as entradas
    /// que faltaram e, no cocotb, quantos testes passaram (as falhas já
    /// saíram nos diagnósticos).
    fn simulation(&self, result: &SimulationResult, outputs: &[PortValues]) {
        let (title, detail, _) = output::simulation_heading(result);
        self.phase(
            &Phase {
                title,
                detail: detail.to_owned(),
                status: result.status,
                failed_step: result.failed_step,
                steps: &result.steps,
                duration_ms: result.duration_ms,
                limit_ms: self.limit_ms,
            },
            &result.diagnostics,
        );
        for port in outputs {
            println!("    Output {}: {}", port.port, port_line(port, &self.root));
        }
        for missing in &result.missing_inputs {
            println!(
                "    {}: Create {} with one value per line (the testbench reads it)",
                paint(WARNING, "Warning"),
                output::relative(missing, &self.root)
            );
        }
        if let Some(tests) = &result.tests {
            let total = tests.passed + tests.failed + tests.skipped;
            let style = if tests.failed > 0 || total == 0 {
                ERROR
            } else {
                OK
            };
            println!(
                "    {}: {} of {total} passed",
                paint(style, "Tests"),
                tests.passed
            );
        }
    }

    /// Uma fase numa linha, como o título dos resumos de `aurora sim`, e
    /// embaixo as mensagens das ferramentas. Da etapa que falhou, o fim do
    /// que ela escreveu: sempre na simulação, cuja saída não passou enquanto
    /// rodava, e nas outras quando nenhuma mensagem de erro diz o que houve.
    /// Com -v, nunca: tudo já passou ao vivo.
    fn phase(&self, phase: &Phase<'_>, diagnostics: &[Diagnostic]) {
        println!(
            "  {} {}: {}",
            paint(BOLD, &phase.title),
            paint(DIM, format!("({})", phase.detail)),
            output::headline(
                phase.status,
                phase.failed_step,
                phase.steps,
                phase.duration_ms,
                phase.limit_ms
            )
        );
        let failed = matches!(
            phase.status,
            Status::Failed | Status::Crashed | Status::TimedOut
        );
        let step = phase
            .failed_step
            .filter(|_| failed)
            .and_then(|f| phase.steps.iter().rev().find(|s| s.step == f));
        let errors = diagnostics.iter().any(|d| d.severity == Severity::Error);
        // Com -v, a saída já passou enquanto rodava.
        let (left_out, tail) = match step {
            Some(step) if !self.verbose && (step.step == Step::Simulate || !errors) => {
                tail(&step.stdout, &step.stderr)
            }
            _ => (0, Vec::new()),
        };
        for d in diagnostics {
            if d.severity == Severity::Info && !self.verbose {
                continue;
            }
            // A linha que o fim da saída já mostra não se repete.
            let first = d.raw.lines().next().unwrap_or_default().trim();
            if tail.iter().any(|line| line.trim() == first) {
                continue;
            }
            println!("    {}", output::format_diagnostic(d));
        }
        if left_out > 0 {
            println!(
                "    {}",
                paint(DIM, format!("... {left_out} earlier lines left out"))
            );
        }
        for line in tail {
            println!("    {} {line}", paint(DIM, "|"));
        }
    }

    /// O fim da rodada: a verificação ou a simulação (os builds já saíram,
    /// um a um), o relatório, se gravado, e o resultado.
    fn finished(&mut self, outcome: &FlowOutcome) {
        if let Some(check) = &outcome.check {
            self.check(check);
        }
        if let Some(simulation) = &outcome.simulation {
            self.simulation(simulation, &outcome.outputs);
        }
        let main_ran = match self.flow {
            Flow::Build => true,
            Flow::Check => outcome.check.is_some(),
            Flow::Simulate => outcome.simulation.is_some(),
        };
        if !main_ran {
            // Um build anterior falhou, e a fase nem começou.
            println!("  {} {}", paint(BOLD, self.main), paint(WARNING, "not run"));
        }
        if self.flow == Flow::Build && outcome.builds.is_empty() {
            println!("  The project has no SAPHO processors");
        }
        if let Some(id) = &outcome.report {
            println!("  {}", paint(DIM, format!("Report {id}")));
        }
        if let Some(error) = &outcome.report_error {
            println!("  {}: Report not saved: {error}", paint(WARNING, "Warning"));
        }
        let style = match outcome.status {
            Status::Succeeded => OK,
            Status::Incomplete | Status::Cancelled => WARNING,
            _ => ERROR,
        };
        let elapsed = self.started.take().map_or(0, |started| {
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
        });
        println!(
            "  {} {}",
            paint(style, output::status_word(outcome.status)),
            paint(DIM, format!("in {}", output::duration(elapsed)))
        );
    }

    fn cancelled(&mut self) {
        self.started = None;
        if self.cancel.is_cancelled() {
            println!("  {}", paint(WARNING, "Cancelled"));
        } else {
            println!(
                "  {}",
                paint(WARNING, "Cancelled: a file changed during the run")
            );
        }
    }

    /// A AURORA não conseguiu rodar a rodada. O watch segue, menos quando o
    /// projeto sumiu (`run` diz que parou).
    fn error(&mut self, error: &ErrorInfo) {
        self.started = None;
        println!("  {}: {}", paint(ERROR, "Error"), error.message);
        if let Some(hint) = output::hint_for_info(error) {
            println!("    {}", paint(DIM, hint));
        }
    }
}

/// O que a linha de uma fase mostra.
struct Phase<'a> {
    title: String,
    detail: String,
    status: Status,
    failed_step: Option<Step>,
    steps: &'a [StepReport],
    duration_ms: u64,
    limit_ms: Option<u64>,
}

/// Os arquivos, a partir da raiz do projeto: até [`NAMED_FILES`] pelo
/// nome, e o resto contado.
fn files(paths: &[Utf8PathBuf], root: &Utf8Path) -> String {
    let names: Vec<&str> = paths
        .iter()
        .take(NAMED_FILES)
        .map(|path| output::relative(path, root).as_str())
        .collect();
    let named = names.join(", ");
    match paths.len().saturating_sub(NAMED_FILES) {
        0 => named,
        more => format!("{named} and {more} more"),
    }
}

/// Os valores de uma porta de saída, até os que cabem na linha.
fn port_line(port: &PortValues, root: &Utf8Path) -> String {
    if let Some(error) = &port.error {
        return paint(WARNING, format!("unreadable: {}", error.message));
    }
    if port.count == 0 {
        return paint(DIM, "no values");
    }
    let mut line = port
        .values
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    if port.count > port.values.len() {
        line += &paint(
            DIM,
            format!(
                " ... ({} more in {})",
                port.count - port.values.len(),
                output::relative(&port.path, root)
            ),
        );
    }
    line
}

/// O fim do que uma etapa escreveu: as últimas [`FAILURE_LINES`] linhas
/// não vazias do stdout e do stderr dela, e quantas ficaram de fora antes.
fn tail<'a>(stdout: &'a str, stderr: &'a str) -> (usize, Vec<&'a str>) {
    let lines: Vec<&str> = stdout
        .lines()
        .chain(stderr.lines())
        .filter(|line| !line.trim().is_empty())
        .collect();
    let left_out = lines.len().saturating_sub(FAILURE_LINES);
    (left_out, lines[left_out..].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_names_three_files_and_counts_the_rest() {
        let root = Utf8Path::new("/p/demo");
        let paths = |names: &[&str]| -> Vec<Utf8PathBuf> {
            names.iter().map(|name| root.join(name)).collect()
        };
        assert_eq!(files(&paths(&["a.v"]), root), "a.v");
        assert_eq!(files(&paths(&["a.v", "b.v", "c.v"]), root), "a.v, b.v, c.v");
        assert_eq!(
            files(&paths(&["a.v", "b.v", "c.v", "d.v", "e.v"]), root),
            "a.v, b.v, c.v and 2 more"
        );
    }

    #[test]
    fn the_tail_keeps_the_last_lines_that_are_not_blank() {
        let stdout: String = (1..=250).map(|i| format!("t={i}\n\n")).collect();
        let (left_out, lines) = tail(&stdout, "ERROR: tb.v:9: x\n");
        assert_eq!(left_out, 51);
        assert_eq!(lines.len(), FAILURE_LINES);
        assert_eq!(lines.first(), Some(&"t=52"));
        assert_eq!(lines.last(), Some(&"ERROR: tb.v:9: x"));
        assert_eq!(tail("a\n", ""), (0, vec!["a"]));
    }

    #[test]
    fn a_port_line_shows_what_fits_and_counts_the_rest() {
        let root = Utf8Path::new("/p/demo");
        let port = |values: Vec<i64>, count: usize| PortValues {
            port: 0,
            path: root.join("soma/soma/output_0.txt"),
            values,
            count,
            error: None,
        };
        assert_eq!(port_line(&port(vec![3, 5], 2), root), "3 5");
        assert!(port_line(&port(vec![], 0), root).contains("no values"));
        let cut = port_line(&port(vec![1, 2], 40), root);
        assert!(cut.starts_with("1 2"), "{cut}");
        assert!(cut.contains("38 more in"), "{cut}");
    }
}
