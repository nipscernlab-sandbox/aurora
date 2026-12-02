//! O modo watch: um fluxo que roda de novo a cada gravação dos arquivos que
//! ele lê, como o `--watch` do `cargo`, do `tsc` e do `aurora learn`.
//!
//! ```text
//!             gravação             debounce sem gravação
//! Esperando ──────────► Agendado ──────────────────────► Rodando(n) ──► Passou(n) | Falhou(n) ──► Esperando
//!     ▲                    ▲                                  │
//!     │                    └───── gravação na rodada ─────────┘  (cancela e reagenda)
//!     └──── fim (o cancelamento do Control)
//! ```
//!
//! [`run`] começa com uma rodada, que mostra o estado de agora, e depois
//! espera. As regras:
//!
//! - **O que vigia.** Só o que o pedido lê, nunca a pasta inteira:
//!   - de um processador, o que está em `<proc>/` fora da pasta de saída
//!     `<proc>/<proc>/`: o fonte, os `input_N.txt`, os arrays e os
//!     cabeçalhos;
//!   - de uma verificação, os arquivos do `.spf`, com o Verilog que os
//!     processadores geraram, que é o que ela verifica; com processador, o
//!     Verilog e o testbench gerados dele;
//!   - da simulação do projeto, os sintetizáveis do `.spf` sem o Verilog
//!     gerado, o testbench e, num testbench cocotb, os `.py` da pasta dele,
//!     que vão para o `PYTHONPATH`;
//!   - o próprio `.spf`.
//!
//!   Arquivos e pastas ocultos e os temporários dos editores (`#x#`, `x~`,
//!   `.swp`) ficam de fora. O que a rodada gera nunca entra, então uma
//!   rodada não dispara a seguinte. A lista é refeita depois de cada rodada,
//!   porque o `.spf` pode ter mudado.
//! - **Como percebe a gravação.** Pela data de modificação e pelo tamanho,
//!   lidos a cada 250 ms, como o `aurora learn`, sem o crate `notify`. A
//!   comparação é de igualdade, não de ordem: um relógio errado ou uma pasta
//!   de rede não escondem a gravação. A rodada começa depois de
//!   [`WatchOptions::debounce_ms`] sem gravação nova, e um editor que grava em
//!   dois passos (trunca e escreve, ou troca de nome) dispara uma rodada só.
//! - **Gravar durante a rodada** a cancela e agenda outra. A exceção é a
//!   compilação do modelo do Verilator ([`Step::Verilate`]): ela vai até o
//!   fim, a execução não começa, e a rodada seguinte pega a mudança.
//!   Cancelar ali faria a próxima compilação recomeçar do zero, e quem grava
//!   a cada poucos segundos nunca veria uma rodada terminar.
//! - **O `.spf` que a própria rodada grava** (o registro do Verilog gerado)
//!   não conta durante a rodada, e a base dele é refeita no fim. Por isso uma
//!   edição do `.spf` feita no meio de uma rodada só é notada na gravação
//!   seguinte.
//! - **Projeto ocupado** por outra operação da AURORA, deste ou de outro
//!   processo (a trava que dá [`AuroraError::OperationInProgress`]): a rodada
//!   avisa ([`WatchEvent::Blocked`]) e tenta de novo a cada segundo, sem
//!   falhar.
//! - **Na fila de um servidor** ([`run_queued`]), como o `aurora serve`, que
//!   atende outros pedidos do mesmo projeto enquanto o watch roda: cada
//!   tentativa de rodada espera a vez na fila dos pedidos do projeto
//!   ([`Queue`]). Um pedido que chega à fila tira a vez da rodada, como uma
//!   gravação: ela para (a compilação do modelo do Verilator vai até o
//!   fim), avisa [`WatchEvent::Blocked`] e volta para a fila, atrás dele.
//!   Assim um pedido não espera a rodada automática terminar (no máximo, a
//!   compilação do modelo) nem acha o projeto travado por ela.
//! - **Erro numa rodada** (um `.spf` inválido no meio da edição, um
//!   componente que falta): [`WatchEvent::RunError`], e o watch volta a
//!   esperar. Só um projeto que sumiu (o `.spf` apagado ou movido) encerra o
//!   watch, com o erro.
//!
//! O [`Project`] é aberto a cada rodada e solto entre elas, e cada rodada é o
//! [`flows::run`] de sempre, sem abrir a onda.
//!
//! ```no_run
//! use aurora_core::flows::FlowRequest;
//! use aurora_core::watch::{self, WatchOptions};
//! use aurora_core::*;
//!
//! # fn main() -> Result<()> {
//! let toolchain = Toolchain::open("/opt/aurora/toolchain")?;
//! let request = FlowRequest::Simulate {
//!     processor: Some("soma".into()),
//!     testbench: None,
//!     simulator: Simulator::Verilator,
//!     fast: true,
//!     timeout_s: None,
//!     open_wave: false,
//! };
//! let options = WatchOptions::new("aurora sim -p soma --fast --watch");
//! // O Ctrl+C (ou o botão de parar) cancela o Control e encerra o watch.
//! let cancel = CancelToken::new();
//! let control = Control::new().with_cancel(cancel.clone());
//! let summary = watch::run(
//!     &toolchain,
//!     "/p/demo",
//!     &request,
//!     &options,
//!     &|event| {
//!         let _ = serde_json::to_string(&event);
//!     },
//!     &control,
//! )?;
//! assert!(summary.runs >= 1);
//! # Ok(()) }
//! ```

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::flows::{self, FlowOptions, FlowOutcome, FlowRequest, Phase, Progress, WavePolicy};
use crate::{
    AuroraError, BuildResult, CancelToken, Control, ErrorInfo, Event, FileRole, Project, Result,
    SourceLanguage, Status, Step, Toolchain,
};

/// De quanto em quanto tempo os arquivos vigiados são lidos.
const POLL: Duration = Duration::from_millis(250);
/// De quanto em quanto tempo, numa espera, o pedido de parar é conferido.
const TICK: Duration = Duration::from_millis(50);
/// A espera entre duas tentativas com o projeto ocupado.
const RETRY: Duration = Duration::from_secs(1);
/// Até quantos níveis abaixo da pasta de um processador a varredura desce.
const MAX_DEPTH: usize = 4;

/// Como o watch roda cada rodada. [`WatchOptions::new`] e os campos ausentes
/// em JSON têm os padrões ditos em cada campo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WatchOptions {
    /// O comando de cada rodada, para o resultado e para o relatório
    /// ([`FlowOptions::command`]): `aurora sim -p soma --fast --watch`.
    pub command: String,
    /// Quanto esperar sem gravação nova antes de rodar, em milissegundos.
    /// Padrão: 300.
    #[serde(default = "default_debounce")]
    pub debounce_ms: u64,
    /// Se as rodadas gravam relatório ([`FlowOptions::report`]). Padrão:
    /// `false`, qualquer que seja a chave do projeto, porque uma rodada por
    /// gravação encheria o histórico; `true` grava; `null` segue a chave.
    #[serde(default = "no_report")]
    pub report: Option<bool>,
    /// O prazo da simulação de cada rodada, em segundos, quando o pedido não
    /// traz o dele (`timeout_s`): um testbench sem `$finish` termina como
    /// `timed_out` em vez de prender o watch. Padrão: 60; `null`, sem prazo.
    /// A compilação não tem prazo: interromper a do Verilator faria a
    /// próxima recomeçar do zero.
    #[serde(default = "default_run_timeout")]
    pub run_timeout_s: Option<u64>,
    /// Repassar ao [`Control`] as linhas que as ferramentas escrevem
    /// ([`Event::Output`]). Padrão: `false`, como a simulação rápida calada
    /// da AURORA IDE: o começo e o fim de cada passo passam, as linhas não, e
    /// o `vvp` nem as escreve uma a uma. O fim da saída de cada passo vem no
    /// resultado de qualquer jeito.
    #[serde(default)]
    pub output: bool,
    /// Quantos valores de cada porta de saída o resultado leva
    /// ([`FlowOptions::port_values_limit`]). Padrão: 0, só a contagem;
    /// `null`, todos.
    #[serde(default = "no_values")]
    pub port_values_limit: Option<usize>,
}

impl WatchOptions {
    /// As opções padrão, com o comando `command`.
    pub fn new(command: impl Into<String>) -> Self {
        WatchOptions {
            command: command.into(),
            debounce_ms: default_debounce(),
            report: no_report(),
            run_timeout_s: default_run_timeout(),
            output: false,
            port_values_limit: no_values(),
        }
    }
}

fn default_debounce() -> u64 {
    300
}

fn no_report() -> Option<bool> {
    Some(false)
}

fn default_run_timeout() -> Option<u64> {
    Some(60)
}

fn no_values() -> Option<usize> {
    Some(0)
}

/// O que o watch diz enquanto roda, na ordem em que acontece. Em JSON, com o
/// tipo em `event`, como os [`Event`]s das ferramentas, e sem nome repetido
/// entre os dois: `{"event": "run_started", "run": 2, "trigger": ["..."]}`.
/// Toda rodada que começa ([`WatchEvent::RunStarted`]) termina com
/// [`WatchEvent::RunFinished`], [`WatchEvent::RunCancelled`] ou
/// [`WatchEvent::RunError`].
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(tag = "event", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WatchEvent {
    /// Os arquivos vigiados: no começo, e de novo depois de uma rodada que
    /// mudou a lista (um arquivo registrado no `.spf`, um fonte criado).
    Watching {
        /// Os arquivos, em ordem; um registrado no `.spf` entra mesmo que
        /// ainda não exista.
        #[schemars(with = "Vec<String>")]
        inputs: Vec<Utf8PathBuf>,
    },
    /// Arquivos vigiados que mudaram, foram criados ou foram apagados.
    Changed {
        /// Os arquivos, em ordem.
        #[schemars(with = "Vec<String>")]
        paths: Vec<Utf8PathBuf>,
    },
    /// Uma rodada começou.
    RunStarted {
        /// O número da rodada, a partir de 1.
        run: u32,
        /// O que mudou desde a rodada anterior; vazio na primeira, que roda
        /// ao começar.
        #[schemars(with = "Vec<String>")]
        trigger: Vec<Utf8PathBuf>,
    },
    /// Uma fase da rodada começou ([`Progress::Phase`]). Vem uma vez por fase
    /// em cada rodada, mesmo quando o projeto ocupado a faz recomeçar.
    Phase {
        /// A rodada.
        run: u32,
        /// A fase.
        phase: Phase,
    },
    /// Um processador da rodada terminou de compilar ([`Progress::Built`]).
    Built {
        /// A rodada.
        run: u32,
        /// O resultado.
        result: BuildResult,
    },
    /// O projeto está ocupado e a rodada espera: pela trava de outra
    /// operação da AURORA, deste ou de outro processo, tentando de novo a
    /// cada segundo; ou, na fila de um servidor ([`run_queued`]), por um
    /// pedido na frente dela, e roda quando ele acabar. Vem uma vez por
    /// rodada.
    Blocked {
        /// A rodada.
        run: u32,
        /// O nome da trava ocupada, como em `operation_in_progress` (o
        /// processador ou o projeto); na fila, o do projeto.
        operation: String,
    },
    /// A rodada foi até o fim; `outcome.status` diz como (`succeeded`,
    /// `failed`, `timed_out`).
    RunFinished {
        /// A rodada.
        run: u32,
        /// O resultado do fluxo.
        outcome: Box<FlowOutcome>,
    },
    /// A rodada foi cancelada: por uma gravação, e outra rodada vem logo, ou
    /// pelo fim do watch.
    RunCancelled {
        /// A rodada.
        run: u32,
    },
    /// A AURORA não conseguiu rodar a rodada (um `.spf` inválido no meio da
    /// edição, um componente que falta); o watch volta a esperar, menos
    /// quando o projeto sumiu, e aí vem [`WatchEvent::Stopped`] com o mesmo
    /// erro.
    RunError {
        /// A rodada.
        run: u32,
        /// O erro.
        error: ErrorInfo,
    },
    /// O watch terminou. É sempre o último evento. Um erro antes de começar
    /// (um pedido que o watch não roda, um projeto que não abre) volta de
    /// [`run`] sem evento nenhum.
    Stopped {
        /// Por que terminou sem ser pedido: o projeto sumiu. Vazio quando o
        /// [`Control`] cancelou.
        error: Option<ErrorInfo>,
    },
}

/// O fim do watch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct WatchSummary {
    /// Quantas rodadas começaram.
    pub runs: u32,
    /// Como terminou a última rodada que foi até o fim
    /// ([`WatchEvent::RunFinished`]); vazio se nenhuma foi.
    pub last: Option<Status>,
}

/// Quem recebe os [`WatchEvent`]s. É chamada de mais de uma thread do watch,
/// uma chamada de cada vez, e deve ser rápida, como o receptor do
/// [`Control`].
pub type WatchFn<'a> = &'a (dyn Fn(WatchEvent) + Sync);

/// A fila dos pedidos de um projeto, num servidor que atende outros pedidos
/// do mesmo projeto enquanto o watch roda ([`run_queued`]). Os pedidos rodam
/// um de cada vez, e cada tentativa de rodada entra na fila como um deles,
/// mas cede a vez: o pedido que chega com ela rodando passa na frente.
pub trait Queue: Sync {
    /// Põe uma tentativa de rodada na fila e espera a vez dela, conferindo
    /// `stop` a cada pouco; `None` quando `stop` manda desistir antes. Se a
    /// vez não vem logo (um pedido roda ou espera na frente), chama
    /// `waiting` antes de esperar.
    fn turn(
        &self,
        stop: &dyn Fn() -> bool,
        waiting: &mut dyn FnMut(),
    ) -> Option<Box<dyn Turn + '_>>;
}

/// A vez de uma tentativa de rodada ([`Queue::turn`]): enquanto ela existe,
/// nenhum outro pedido da fila roda. Soltá-la devolve a vez à fila.
pub trait Turn: Send + Sync {
    /// Um pedido chegou à fila e espera: a rodada para (a compilação do
    /// modelo do Verilator vai até o fim) e volta para a fila, atrás dele.
    /// O watch pergunta a cada 50 ms.
    fn wanted(&self) -> bool;
}

/// Vigia as entradas de `request` no projeto `project` (o `.spf` ou a pasta
/// dele, como em [`Project::open`]) e roda o fluxo a cada gravação, até
/// `control` ser cancelado.
///
/// O watch roda compilar ([`FlowRequest::Build`]), verificar
/// ([`FlowRequest::Check`]) e simular ([`FlowRequest::Simulate`], sem abrir
/// a onda: cada gravação abriria uma janela). As linhas das ferramentas, com
/// [`WatchOptions::output`], e o começo e o fim de cada passo chegam pelo
/// receptor de `control`; o resto, por `events`.
///
/// # Erros
///
/// - [`AuroraError::Unsupported`] para outro fluxo, e
///   [`AuroraError::InvalidParameter`] para uma simulação com `open_wave`;
/// - os de [`Project::open`] e [`AuroraError::ProcessorNotFound`] para um
///   processador do pedido que não está no projeto, antes de qualquer
///   rodada;
/// - o erro da rodada que achou o projeto sumido, depois de
///   [`WatchEvent::Stopped`] com ele.
pub fn run(
    toolchain: &Toolchain,
    project: impl AsRef<Utf8Path>,
    request: &FlowRequest,
    options: &WatchOptions,
    events: WatchFn<'_>,
    control: &Control,
) -> Result<WatchSummary> {
    let opened = prepare(project.as_ref(), request)?;
    start(toolchain, opened, request, options, events, control, None)
}

/// [`run`] na fila dos pedidos do projeto, num servidor que atende outros
/// pedidos do mesmo projeto enquanto o watch roda (o `aurora serve`): cada
/// tentativa de rodada espera a vez em `queue`, e um pedido que chega à fila
/// a tira da rodada, que volta para a fila atrás dele. O bundle vem de
/// `toolchain`, chamada depois de conferir o pedido e o projeto, como em
/// [`flows::run_with`]: um pedido errado dá o erro dele antes do bundle.
///
/// # Erros
///
/// Os de [`run`] e o de `toolchain`.
#[allow(clippy::too_many_arguments)]
pub fn run_queued<E: From<AuroraError>>(
    toolchain: impl FnOnce() -> std::result::Result<Toolchain, E>,
    project: impl AsRef<Utf8Path>,
    request: &FlowRequest,
    options: &WatchOptions,
    events: WatchFn<'_>,
    control: &Control,
    queue: &dyn Queue,
) -> std::result::Result<WatchSummary, E> {
    let opened = prepare(project.as_ref(), request)?;
    let toolchain = toolchain()?;
    Ok(start(
        &toolchain,
        opened,
        request,
        options,
        events,
        control,
        Some(queue),
    )?)
}

/// O projeto aberto, depois de conferir que o watch roda `request` nele.
fn prepare(project: &Utf8Path, request: &FlowRequest) -> Result<Project> {
    accept(request)?;
    let opened = Project::open(project)?;
    for name in request.processors() {
        opened.require_processor(name)?;
    }
    Ok(opened)
}

/// O watch de [`run`] e [`run_queued`], com o projeto já conferido.
fn start(
    toolchain: &Toolchain,
    opened: Project,
    request: &FlowRequest,
    options: &WatchOptions,
    events: WatchFn<'_>,
    control: &Control,
    queue: Option<&dyn Queue>,
) -> Result<WatchSummary> {
    // Uma chamada de `events` de cada vez.
    let serial = Mutex::new(());
    let emit = |event: WatchEvent| {
        let _serial = lock(&serial);
        events(event);
    };
    let request = deadline(request, options.run_timeout_s);
    let inputs = Inputs::of(&opened, &request);
    let mut watch = Watch {
        toolchain,
        options,
        control,
        emit: &emit,
        queue,
        name: opened.name().to_owned(),
        spf: opened.spf_path().to_owned(),
        snapshot: Snapshot::scan(&inputs),
        inputs,
        request,
        announced: Vec::new(),
        runs: 0,
        last: None,
    };
    drop(opened);
    watch.announce();
    let result = watch.watch();
    emit(WatchEvent::Stopped {
        error: result.as_ref().err().map(ErrorInfo::from),
    });
    result.map(|()| WatchSummary {
        runs: watch.runs,
        last: watch.last,
    })
}

/// Recusa o que o watch não roda.
fn accept(request: &FlowRequest) -> Result<()> {
    match request {
        FlowRequest::Simulate {
            open_wave: true, ..
        } => Err(AuroraError::InvalidParameter {
            name: "open_wave".into(),
            value: "true".into(),
            reason: "The watch does not open the wave: every save would open a window".into(),
        }),
        FlowRequest::Build { .. } | FlowRequest::Check { .. } | FlowRequest::Simulate { .. } => {
            Ok(())
        }
        other => Err(AuroraError::Unsupported(format!(
            "The watch runs build, check and simulate, not {}",
            other.name()
        ))),
    }
}

/// `request` com o prazo de rodada na simulação que não traz o dela.
fn deadline(request: &FlowRequest, timeout_s: Option<u64>) -> FlowRequest {
    let mut request = request.clone();
    if let FlowRequest::Simulate {
        timeout_s: own @ None,
        ..
    } = &mut request
    {
        *own = timeout_s;
    }
    request
}

/// O estado do watch entre as rodadas.
struct Watch<'a> {
    toolchain: &'a Toolchain,
    options: &'a WatchOptions,
    control: &'a Control,
    emit: &'a (dyn Fn(WatchEvent) + Sync),
    /// A fila dos pedidos do projeto ([`run_queued`]).
    queue: Option<&'a dyn Queue>,
    /// O nome do projeto, para o [`WatchEvent::Blocked`] da fila.
    name: String,
    /// O pedido, já com o prazo de rodada.
    request: FlowRequest,
    spf: Utf8PathBuf,
    inputs: Inputs,
    snapshot: Snapshot,
    /// A lista do último [`WatchEvent::Watching`].
    announced: Vec<Utf8PathBuf>,
    runs: u32,
    last: Option<Status>,
}

/// Como uma rodada acabou, com o que mudou durante ela.
enum Round {
    Finished {
        outcome: Box<FlowOutcome>,
        changes: Changes,
    },
    Cancelled {
        changes: Changes,
    },
    Failed {
        error: AuroraError,
        changes: Changes,
    },
}

/// Por que uma tentativa de rodada não foi até o fim: o projeto estava
/// ocupado.
enum Busy {
    /// A trava de outra operação da AURORA, com o nome dela: a tentativa
    /// seguinte vem daqui a [`RETRY`].
    Lock(String),
    /// Um pedido da fila quis o projeto: a tentativa seguinte vem com a
    /// próxima vez, depois dele.
    Queue,
}

impl Watch<'_> {
    /// A máquina de estados, até o cancelamento (`Ok`) ou um projeto que
    /// sumiu (`Err`).
    fn watch(&mut self) -> Result<()> {
        // A primeira rodada roda ao começar, sem esperar.
        let mut pending = Some(Changes::default());
        loop {
            let Some(mut changes) = pending.take() else {
                // Esperando.
                if !self.pause(POLL) {
                    return Ok(());
                }
                let mut changes = Changes::default();
                changes.add(self.poll(None));
                pending = changes.any();
                continue;
            };
            // Agendado: espera as gravações pararem.
            let debounce = Duration::from_millis(self.options.debounce_ms);
            while let Some(at) = changes.at {
                let quiet = at.elapsed();
                if quiet >= debounce {
                    break;
                }
                if !self.pause((debounce - quiet).min(POLL)) {
                    return Ok(());
                }
                changes.add(self.poll(None));
            }
            if self.control.is_cancelled() {
                return Ok(());
            }
            self.runs += 1;
            let run = self.runs;
            (self.emit)(WatchEvent::RunStarted {
                run,
                trigger: changes.paths,
            });
            match self.round(run) {
                Round::Finished { outcome, changes } => {
                    self.last = Some(outcome.status);
                    (self.emit)(WatchEvent::RunFinished { run, outcome });
                    pending = changes.any();
                }
                Round::Cancelled { changes } => {
                    (self.emit)(WatchEvent::RunCancelled { run });
                    pending = changes.any();
                }
                Round::Failed { error, changes } => {
                    (self.emit)(WatchEvent::RunError {
                        run,
                        error: ErrorInfo::from(&error),
                    });
                    if self.gone() {
                        // O projeto sumiu: não há mais o que vigiar.
                        return Err(error);
                    }
                    pending = changes.any();
                }
            }
            if self.control.is_cancelled() {
                return Ok(());
            }
            self.refresh();
        }
    }

    /// A rodada `run`, tentando de novo enquanto o projeto estiver ocupado.
    fn round(&mut self, run: u32) -> Round {
        let blocked = Cell::new(false);
        // As fases já avisadas nesta rodada: a tentativa refeita não as
        // repete.
        let said = Mutex::new(Vec::new());
        loop {
            let busy = match self.attempt(run, &said, &blocked) {
                Ok(round) => return round,
                Err(busy) => busy,
            };
            match busy {
                Busy::Lock(operation) => {
                    self.block(run, &blocked, operation);
                    if !self.pause(RETRY) {
                        return Round::Cancelled {
                            changes: Changes::default(),
                        };
                    }
                }
                // A próxima vez já vem depois do pedido que passou na frente.
                Busy::Queue => {
                    self.block(run, &blocked, self.name.clone());
                    if self.control.is_cancelled() {
                        return Round::Cancelled {
                            changes: Changes::default(),
                        };
                    }
                }
            }
            // O que mudou na espera entra na próxima tentativa, que lê os
            // arquivos de agora: não agenda outra rodada. O `.spf` não conta,
            // porque o começo da tentativa pode tê-lo gravado antes de achar
            // o projeto ocupado.
            let spf = self.spf.clone();
            self.poll(Some(&spf));
        }
    }

    /// [`WatchEvent::Blocked`], se a rodada `run` ainda não o deu.
    fn block(&self, run: u32, blocked: &Cell<bool>, operation: String) {
        if !blocked.replace(true) {
            (self.emit)(WatchEvent::Blocked { run, operation });
        }
    }

    /// Uma tentativa da rodada `run`; `Err` quando o projeto está ocupado.
    /// Com fila, a tentativa espera a vez nela antes de começar e a devolve
    /// no fim. Enquanto o fluxo roda, uma thread lê os arquivos e para a
    /// rodada numa gravação, no fim do watch ou quando um pedido da fila
    /// quer o projeto.
    fn attempt(
        &mut self,
        run: u32,
        said: &Mutex<Vec<Phase>>,
        blocked: &Cell<bool>,
    ) -> std::result::Result<Round, Busy> {
        let turn = match self.queue {
            None => None,
            Some(queue) => {
                let mut waiting = || self.block(run, blocked, self.name.clone());
                let stop = || self.control.is_cancelled();
                match queue.turn(&stop, &mut waiting) {
                    Some(turn) => Some(turn),
                    None => {
                        return Ok(Round::Cancelled {
                            changes: Changes::default(),
                        });
                    }
                }
            }
        };
        // Um pedido já esperava atrás da vez: passa na frente sem a rodada
        // começar.
        if turn.as_ref().is_some_and(|turn| turn.wanted()) {
            return Err(Busy::Queue);
        }
        let turn = turn.as_deref();
        let token = CancelToken::new();
        let steps = Arc::new(Mutex::new(Steps::default()));
        let control = self.control.child(token.clone(), self.options.output, {
            let (steps, token) = (steps.clone(), token.clone());
            move |event: &Event| observe(&steps, &token, event)
        });
        let options = FlowOptions {
            command: self.options.command.clone(),
            started: None,
            wave: WavePolicy::None,
            viewer_opener: None,
            port_values_limit: self.options.port_values_limit,
            report: self.options.report,
        };
        let emit = self.emit;
        let progress = |progress: Progress<'_>| match progress {
            Progress::Phase(phase) => {
                let new = {
                    let mut said = lock(said);
                    let new = !said.contains(&phase);
                    if new {
                        said.push(phase);
                    }
                    new
                };
                if new {
                    emit(WatchEvent::Phase { run, phase });
                }
            }
            Progress::Built(result) => emit(WatchEvent::Built {
                run,
                result: result.clone(),
            }),
            _ => {}
        };
        let outer = self.control;
        let (toolchain, request) = (self.toolchain, &self.request);
        let (spf, inputs, snapshot) = (&self.spf, &self.inputs, &mut self.snapshot);
        let done = AtomicBool::new(false);
        let (result, (changes, yielded)) = std::thread::scope(|scope| {
            let poller = scope.spawn(|| {
                let mut found = Changes::default();
                let mut yielded = false;
                let mut read = Instant::now();
                while !done.load(Ordering::SeqCst) {
                    std::thread::sleep(TICK);
                    if outer.is_cancelled() {
                        token.cancel();
                    }
                    if !yielded && turn.is_some_and(|turn| turn.wanted()) {
                        yielded = true;
                        stop_after_step(&steps, &token);
                    }
                    if read.elapsed() < POLL {
                        continue;
                    }
                    read = Instant::now();
                    let paths = snapshot.update(inputs, Some(spf));
                    if paths.is_empty() {
                        continue;
                    }
                    emit(WatchEvent::Changed {
                        paths: paths.clone(),
                    });
                    found.add(paths);
                    stop_after_step(&steps, &token);
                }
                (found, yielded)
            });
            let result = Project::open(spf).and_then(|mut project| {
                flows::run(
                    toolchain,
                    &mut project,
                    request,
                    &options,
                    &progress,
                    &control,
                )
            });
            done.store(true, Ordering::SeqCst);
            let found = poller
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            (result, found)
        });
        if outer.is_cancelled() {
            return Ok(Round::Cancelled { changes });
        }
        match result {
            // O que mudou durante a tentativa entra na próxima, que começa
            // do zero com os arquivos de agora.
            Err(AuroraError::OperationInProgress { name }) => Err(Busy::Lock(name)),
            Err(error) => Ok(Round::Failed { error, changes }),
            // Parada só para dar a vez: a mesma rodada roda de novo depois do
            // pedido. Com uma gravação no meio, quem manda é a gravação, e
            // vem outra rodada.
            Ok(outcome)
                if outcome.status == Status::Cancelled && yielded && changes.paths.is_empty() =>
            {
                Err(Busy::Queue)
            }
            Ok(outcome) if outcome.status == Status::Cancelled => Ok(Round::Cancelled { changes }),
            Ok(outcome) => Ok(Round::Finished {
                outcome: Box::new(outcome),
                changes,
            }),
        }
    }

    /// O `.spf` sumiu de vez: não está lá agora nem um instante depois. No
    /// Windows, outra gravação do `.spf` (que troca o arquivo por rename) o
    /// tira do lugar por alguns milissegundos.
    fn gone(&self) -> bool {
        !self.spf.is_file() && {
            std::thread::sleep(Duration::from_millis(200));
            !self.spf.is_file()
        }
    }

    /// Espera `duration` em pedaços de [`TICK`]; `false` se o watch foi
    /// cancelado no meio.
    fn pause(&self, duration: Duration) -> bool {
        let end = Instant::now() + duration;
        loop {
            if self.control.is_cancelled() {
                return false;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(TICK));
        }
    }

    /// Lê os arquivos de novo e avisa o que mudou; `ignore` não conta (o
    /// `.spf` durante uma rodada).
    fn poll(&mut self, ignore: Option<&Utf8Path>) -> Vec<Utf8PathBuf> {
        let paths = self.snapshot.update(&self.inputs, ignore);
        if !paths.is_empty() {
            (self.emit)(WatchEvent::Changed {
                paths: paths.clone(),
            });
        }
        paths
    }

    /// Depois de uma rodada: a lista refeita do `.spf` de agora (sem
    /// conseguir abri-lo, fica a de antes) e a base do que a rodada pode ter
    /// gravado.
    fn refresh(&mut self) {
        if let Ok(project) = Project::open(&self.spf) {
            self.inputs = Inputs::of(&project, &self.request);
        }
        self.snapshot.rebase(&self.inputs, &self.spf);
        self.announce();
    }

    /// [`WatchEvent::Watching`], quando a lista mudou desde o último.
    fn announce(&mut self) {
        let inputs = self.snapshot.paths();
        if inputs != self.announced {
            self.announced = inputs.clone();
            (self.emit)(WatchEvent::Watching { inputs });
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// O que a rodada sabe dos passos das ferramentas.
#[derive(Debug, Default)]
struct Steps {
    /// O passo rodando agora.
    running: Option<Step>,
    /// A rodada tem de parar: uma gravação chegou, ou um pedido da fila
    /// quer o projeto.
    pending: bool,
}

/// Para a rodada já ou, durante a compilação do modelo do Verilator, no fim
/// dela ([`observe`]).
fn stop_after_step(steps: &Mutex<Steps>, token: &CancelToken) {
    let mut steps = lock(steps);
    steps.pending = true;
    if steps.running != Some(Step::Verilate) {
        token.cancel();
    }
}

/// O que a rodada faz a cada evento do core: guarda o passo que está
/// rodando e, no fim de um passo com uma gravação pendente, cancela antes do
/// próximo. É assim que a compilação do modelo do Verilator, que o watch não
/// interrompe, termina e a execução não começa.
fn observe(steps: &Mutex<Steps>, token: &CancelToken, event: &Event) {
    match event {
        Event::StepStarted { step, .. } => lock(steps).running = Some(*step),
        Event::StepFinished { .. } => {
            let mut steps = lock(steps);
            steps.running = None;
            if steps.pending {
                token.cancel();
            }
        }
        _ => {}
    }
}

/// O que mudou, sem repetir, e quando foi a última mudança (`None`: nada
/// mudou).
#[derive(Debug, Default)]
struct Changes {
    paths: Vec<Utf8PathBuf>,
    at: Option<Instant>,
}

impl Changes {
    fn add(&mut self, paths: Vec<Utf8PathBuf>) {
        if paths.is_empty() {
            return;
        }
        for path in paths {
            if !self.paths.contains(&path) {
                self.paths.push(path);
            }
        }
        self.at = Some(Instant::now());
    }

    /// `Some` se algo mudou.
    fn any(self) -> Option<Changes> {
        (!self.paths.is_empty()).then_some(self)
    }
}

/// O que a rodada lê: os arquivos vigiados um a um e as pastas varridas a
/// cada leitura.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Inputs {
    files: BTreeSet<Utf8PathBuf>,
    dirs: Vec<Dir>,
}

/// Uma pasta varrida a cada leitura: a de um processador, sem a pasta de
/// saída, ou a de um testbench cocotb, só com os `.py`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Dir {
    path: Utf8PathBuf,
    /// A subpasta que fica de fora: a pasta de saída do processador.
    skip: Option<String>,
    /// Só os `.py`, sem descer.
    python: bool,
}

impl Inputs {
    /// As entradas de `request` (um pedido que passou por [`accept`]) no
    /// projeto como ele está.
    fn of(project: &Project, request: &FlowRequest) -> Inputs {
        let mut inputs = Inputs {
            files: BTreeSet::from([project.spf_path().to_owned()]),
            dirs: Vec::new(),
        };
        let resolve = |path: &Utf8Path| project.root().join(path);
        match request {
            FlowRequest::Build { processors } => inputs.sources(project, processors),
            FlowRequest::Check {
                file,
                processor: Some(name),
                ..
            } => {
                // O Verilog e o testbench que o build do processador gerou: é
                // o que a verificação dele lê.
                if let Some(processor) = project.processor(name) {
                    inputs
                        .files
                        .extend([processor.verilog_path(), processor.testbench_path()]);
                }
                inputs.files.extend(file.as_deref().map(resolve));
            }
            FlowRequest::Check {
                file,
                processor: None,
                ..
            } => {
                // O que está no `.spf`, com o Verilog gerado, que a
                // verificação não regrava. O cocotb não entra nela.
                inputs.files.extend(
                    [FileRole::Synthesizable, FileRole::Testbench]
                        .into_iter()
                        .flat_map(|role| project.files(role))
                        .filter(|f| f.language != Some(SourceLanguage::Python))
                        .map(|f| f.path),
                );
                inputs.files.extend(file.as_deref().map(resolve));
            }
            FlowRequest::Simulate {
                processor: Some(name),
                ..
            } => inputs.sources(project, std::slice::from_ref(name)),
            FlowRequest::Simulate {
                processor: None,
                testbench,
                ..
            } => {
                inputs.sources(project, &[]);
                // O que o YANC gera na pasta de saída de um processador (o
                // Verilog e o testbench): a rodada regrava ao compilar, e
                // uma gravação no meio da rodada a cancela. Vigiado, cada
                // rodada cancelava a si mesma, sem fim. Quem muda o gerado
                // é o fonte do processador, que já está na lista.
                let generated = |path: &Utf8Path| {
                    project
                        .processors()
                        .iter()
                        .any(|p| path.starts_with(&p.output_dir))
                };
                inputs.files.extend(
                    project
                        .files(FileRole::Synthesizable)
                        .into_iter()
                        .map(|f| f.path)
                        .filter(|path| !generated(path)),
                );
                // O testbench gerado é o do projeto quando o usuário não
                // escolheu outro: o build o registra no `.spf`.
                let testbench = testbench
                    .as_deref()
                    .map(resolve)
                    .or_else(|| project.testbench())
                    .filter(|path| !generated(path));
                if let Some(testbench) = testbench {
                    if SourceLanguage::of(&testbench) == Some(SourceLanguage::Python)
                        && let Some(dir) = testbench.parent()
                    {
                        inputs.dirs.push(Dir {
                            path: dir.to_owned(),
                            skip: None,
                            python: true,
                        });
                    }
                    inputs.files.insert(testbench);
                }
            }
            // Os outros fluxos não passam de [`accept`].
            _ => {}
        }
        inputs
    }

    /// As pastas dos processadores `names` (vazio: todos).
    fn sources(&mut self, project: &Project, names: &[String]) {
        for processor in project.processors() {
            if names.is_empty() || names.contains(&processor.name) {
                self.dirs.push(Dir {
                    path: processor.dir.clone(),
                    skip: Some(processor.name.clone()),
                    python: false,
                });
            }
        }
    }

    /// `path` está nestas entradas: é um dos arquivos ou fica numa das
    /// pastas.
    fn covers(&self, path: &Utf8Path) -> bool {
        self.files.contains(path) || self.dirs.iter().any(|dir| path.starts_with(&dir.path))
    }
}

/// Data de modificação e tamanho de um arquivo.
type Stamp = (Option<SystemTime>, u64);

/// O que foi visto de cada arquivo vigiado; `None` para um arquivo
/// registrado que não existe.
#[derive(Debug, Default)]
struct Snapshot(BTreeMap<Utf8PathBuf, Option<Stamp>>);

impl Snapshot {
    /// Lê agora tudo o que `inputs` vigia.
    fn scan(inputs: &Inputs) -> Snapshot {
        let mut seen = BTreeMap::new();
        for file in &inputs.files {
            seen.insert(file.clone(), stamp(file));
        }
        for dir in &inputs.dirs {
            walk(dir, &dir.path, 0, &mut seen);
        }
        Snapshot(seen)
    }

    fn paths(&self) -> Vec<Utf8PathBuf> {
        self.0.keys().cloned().collect()
    }

    /// Lê de novo e devolve, em ordem, o que mudou desde a última leitura
    /// (data ou tamanho diferentes, arquivo criado ou apagado), guardando a
    /// leitura nova. `ignore` fica como estava, sem contar.
    fn update(&mut self, inputs: &Inputs, ignore: Option<&Utf8Path>) -> Vec<Utf8PathBuf> {
        let mut now = Snapshot::scan(inputs).0;
        if let Some(path) = ignore {
            match self.0.get(path) {
                Some(seen) => {
                    now.insert(path.to_owned(), *seen);
                }
                None => {
                    now.remove(path);
                }
            }
        }
        let mut changed: Vec<Utf8PathBuf> = now
            .iter()
            .filter(|(path, stamp)| self.0.get(*path) != Some(*stamp))
            .map(|(path, _)| path.clone())
            .collect();
        changed.extend(
            self.0
                .keys()
                .filter(|path| !now.contains_key(*path))
                .cloned(),
        );
        changed.sort();
        self.0 = now;
        changed
    }

    /// A base depois de uma rodada, com a lista `inputs` refeita. O `.spf`,
    /// que a rodada pode ter gravado, e os arquivos que acabaram de entrar
    /// nele ficam com o que estão agora. O resto fica com o que já tinha, e
    /// a próxima leitura nota o que mudou no meio, inclusive um arquivo
    /// criado numa pasta vigiada. Um `.spf` que não está lá não vira base:
    /// apagado no fim da rodada, a próxima leitura o nota, e o watch
    /// termina.
    fn rebase(&mut self, inputs: &Inputs, spf: &Utf8Path) {
        self.0.retain(|path, _| inputs.covers(path));
        for file in &inputs.files {
            let now = stamp(file);
            if (file == spf && now.is_some()) || !self.0.contains_key(file) {
                self.0.insert(file.clone(), now);
            }
        }
    }
}

/// Junta em `seen` os arquivos de `path`, uma pasta `depth` níveis abaixo da
/// de `dir`.
fn walk(dir: &Dir, path: &Utf8Path, depth: usize, seen: &mut BTreeMap<Utf8PathBuf, Option<Stamp>>) {
    let Ok(entries) = path.read_dir_utf8() else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if is_noise(name) {
            continue;
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let output = depth == 0
                && dir
                    .skip
                    .as_deref()
                    .is_some_and(|skip| skip.eq_ignore_ascii_case(name));
            if !dir.python && !output && depth < MAX_DEPTH {
                walk(dir, entry.path(), depth + 1, seen);
            }
            continue;
        }
        if dir.python
            && !entry
                .path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
        {
            continue;
        }
        if let Some(stamp) = stamp(entry.path()) {
            seen.insert(entry.path().to_owned(), Some(stamp));
        }
    }
}

/// O que não é entrada de ninguém: arquivos e pastas ocultos (o `.swp` do
/// Vim, o `.git`) e os temporários dos editores (o `#x#` do Emacs, o `x~`).
fn is_noise(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.starts_with('.')
        || name.starts_with('#')
        || name.ends_with('#')
        || name.ends_with('~')
        || [".swp", ".swo", ".swx", ".tmp"]
            .iter()
            .any(|ext| lower.ends_with(ext))
}

/// A data e o tamanho de `path`; `None` se não é um arquivo.
fn stamp(path: &Utf8Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then(|| (meta.modified().ok(), meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Language, NewProcessor, Simulator};

    fn project() -> (tempfile::TempDir, Project) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8PathBuf::from_path_buf(dunce::canonicalize(tmp.path()).unwrap()).unwrap();
        let mut project = Project::create(&dir, "p").unwrap();
        project
            .add_processor(&NewProcessor::new("soma", Language::Cmm))
            .unwrap();
        (tmp, project)
    }

    fn simulate(processor: Option<&str>) -> FlowRequest {
        simulation(processor, None, false)
    }

    fn simulation(processor: Option<&str>, timeout_s: Option<u64>, open_wave: bool) -> FlowRequest {
        FlowRequest::Simulate {
            processor: processor.map(str::to_owned),
            testbench: None,
            simulator: Simulator::Icarus,
            fast: false,
            timeout_s,
            open_wave,
        }
    }

    fn names(root: &Utf8Path, paths: &[Utf8PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|p| p.strip_prefix(root).unwrap().as_str().replace('\\', "/"))
            .collect()
    }

    #[test]
    fn the_watch_refuses_what_it_does_not_run() {
        assert!(accept(&simulate(None)).is_ok());
        assert!(accept(&FlowRequest::Build { processors: vec![] }).is_ok());
        let wave = simulation(None, None, true);
        assert_eq!(accept(&wave).unwrap_err().code(), "invalid_parameter");
        let synth = FlowRequest::Synthesize {
            processor: None,
            schematic: false,
            module: None,
            open_viewer: false,
        };
        assert_eq!(accept(&synth).unwrap_err().code(), "unsupported");
    }

    #[test]
    fn the_round_deadline_fills_only_a_simulation_without_its_own() {
        match deadline(&simulate(None), Some(60)) {
            FlowRequest::Simulate { timeout_s, .. } => assert_eq!(timeout_s, Some(60)),
            other => panic!("{other:?}"),
        }
        let own = simulation(None, Some(5), false);
        match deadline(&own, Some(60)) {
            FlowRequest::Simulate { timeout_s, .. } => assert_eq!(timeout_s, Some(5)),
            other => panic!("{other:?}"),
        }
        let build = FlowRequest::Build { processors: vec![] };
        assert_eq!(deadline(&build, Some(60)), build);
    }

    #[test]
    fn a_processor_is_watched_without_its_output_folder_and_editor_leftovers() {
        let (_tmp, project) = project();
        let root = project.root().to_owned();
        let dir = root.join("soma");
        std::fs::write(dir.join("input_0.txt"), "1\n").unwrap();
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib/util.h"), "").unwrap();
        // O que o YANC e os editores deixam.
        std::fs::create_dir_all(dir.join("soma")).unwrap();
        std::fs::write(dir.join("soma/soma.v"), "").unwrap();
        for noise in [".soma.cmm.swp", "#soma.cmm#", "soma.cmm~", "x.TMP"] {
            std::fs::write(dir.join(noise), "").unwrap();
        }
        let inputs = Inputs::of(&project, &simulate(Some("soma")));
        assert_eq!(
            names(&root, &Snapshot::scan(&inputs).paths()),
            [
                "p.spf",
                "soma/input_0.txt",
                "soma/lib/util.h",
                "soma/soma.cmm"
            ]
        );
        // Compilar vigia o mesmo; o projeto sem processador, as pastas de
        // todos.
        let build = Inputs::of(&project, &FlowRequest::Build { processors: vec![] });
        assert_eq!(build, inputs);
    }

    #[test]
    fn the_project_simulation_leaves_out_the_generated_verilog() {
        let (_tmp, mut project) = project();
        let root = project.root().to_owned();
        project
            .add_file(
                FileRole::Synthesizable,
                "rtl/top.v",
                Some("module top; endmodule\n"),
            )
            .unwrap();
        project
            .add_file(
                FileRole::Testbench,
                "rtl/test_top.py",
                Some("import cocotb\n"),
            )
            .unwrap();
        std::fs::write(root.join("rtl/helpers.py"), "").unwrap();
        // O Verilog gerado registrado no `.spf`, como o build deixa.
        std::fs::create_dir_all(root.join("soma/soma")).unwrap();
        std::fs::write(root.join("soma/soma/soma.v"), "module soma; endmodule\n").unwrap();
        project
            .add_file(FileRole::Synthesizable, "soma/soma/soma.v", None)
            .unwrap();
        let inputs = Inputs::of(&project, &simulate(None));
        assert_eq!(
            names(&root, &Snapshot::scan(&inputs).paths()),
            [
                "p.spf",
                "rtl/helpers.py",
                "rtl/test_top.py",
                "rtl/top.v",
                "soma/soma.cmm"
            ]
        );
        // A verificação lê o Verilog gerado, e não o Python.
        let check = FlowRequest::Check {
            file: None,
            processor: None,
            lint: false,
        };
        assert_eq!(
            names(
                &root,
                &Snapshot::scan(&Inputs::of(&project, &check)).paths()
            ),
            ["p.spf", "rtl/top.v", "soma/soma/soma.v"]
        );
    }

    #[test]
    fn the_project_simulation_leaves_out_the_testbench_the_build_regenerates() {
        // Um projeto só com processadores: o testbench que o YANC gera é o do
        // projeto. A rodada o regrava ao compilar, e vigiá-lo cancelava cada
        // rodada pela própria gravação.
        let (_tmp, mut project) = project();
        let root = project.root().to_owned();
        std::fs::create_dir_all(root.join("soma/soma")).unwrap();
        std::fs::write(
            root.join("soma/soma/soma_tb.v"),
            "module soma_tb; endmodule\n",
        )
        .unwrap();
        project.set_testbench("soma/soma/soma_tb.v").unwrap();
        assert_eq!(
            names(&root, &[project.testbench().unwrap()]),
            ["soma/soma/soma_tb.v"]
        );
        let inputs = Inputs::of(&project, &simulate(None));
        assert_eq!(
            names(&root, &Snapshot::scan(&inputs).paths()),
            ["p.spf", "soma/soma.cmm"]
        );
        // Pedido pelo nome, o mesmo.
        let named = FlowRequest::Simulate {
            processor: None,
            testbench: Some("soma/soma/soma_tb.v".into()),
            simulator: Simulator::Icarus,
            fast: false,
            timeout_s: None,
            open_wave: false,
        };
        assert_eq!(Inputs::of(&project, &named), inputs);
    }

    #[test]
    fn a_read_sees_changes_creations_and_deletions_once() {
        let (_tmp, project) = project();
        let root = project.root().to_owned();
        let inputs = Inputs::of(&project, &simulate(Some("soma")));
        let mut snapshot = Snapshot::scan(&inputs);
        assert!(snapshot.update(&inputs, None).is_empty());

        let source = root.join("soma/soma.cmm");
        std::fs::write(&source, "void main() {}\n// mudou\n").unwrap();
        std::fs::write(root.join("soma/input_0.txt"), "1\n").unwrap();
        assert_eq!(
            names(&root, &snapshot.update(&inputs, None)),
            ["soma/input_0.txt", "soma/soma.cmm"]
        );
        assert!(snapshot.update(&inputs, None).is_empty(), "uma vez só");

        std::fs::remove_file(root.join("soma/input_0.txt")).unwrap();
        assert_eq!(
            names(&root, &snapshot.update(&inputs, None)),
            ["soma/input_0.txt"]
        );

        // O `.spf` ignorado durante a rodada fica com a base de antes.
        let spf = project.spf_path().to_owned();
        let text = std::fs::read_to_string(&spf).unwrap();
        std::fs::write(&spf, format!("{text}\n")).unwrap();
        assert!(snapshot.update(&inputs, Some(&spf)).is_empty());
        assert_eq!(names(&root, &snapshot.update(&inputs, None)), ["p.spf"]);
    }

    #[test]
    fn the_rebase_takes_the_spf_and_new_registrations_but_not_new_sources() {
        let (_tmp, mut project) = project();
        let root = project.root().to_owned();
        let spf = project.spf_path().to_owned();
        let mut inputs = Inputs::of(&project, &simulate(None));
        let mut snapshot = Snapshot::scan(&inputs);

        // A rodada registra um arquivo (grava o `.spf`), e um fonte novo
        // aparece na pasta do processador no meio dela.
        project
            .add_file(
                FileRole::Synthesizable,
                "rtl/novo.v",
                Some("module novo; endmodule\n"),
            )
            .unwrap();
        std::fs::write(root.join("soma/tabela.txt"), "1\n").unwrap();
        inputs = Inputs::of(&Project::open(&spf).unwrap(), &simulate(None));
        snapshot.rebase(&inputs, &spf);
        assert_eq!(
            names(&root, &snapshot.update(&inputs, None)),
            ["soma/tabela.txt"],
            "o .spf e o arquivo registrado entram na base; o fonte novo é mudança"
        );
    }

    #[test]
    fn an_spf_deleted_before_the_rebase_is_still_a_change() {
        let (_tmp, project) = project();
        let spf = project.spf_path().to_owned();
        let inputs = Inputs::of(&project, &simulate(None));
        let mut snapshot = Snapshot::scan(&inputs);
        std::fs::remove_file(&spf).unwrap();
        snapshot.rebase(&inputs, &spf);
        assert_eq!(snapshot.update(&inputs, None), [spf]);
    }

    #[test]
    fn a_save_during_the_model_build_cancels_only_when_the_step_ends() {
        use crate::process::Invocation;
        use crate::{Termination, Tool};

        let steps = Mutex::new(Steps::default());
        let token = CancelToken::new();
        let started = Event::StepStarted {
            step: Step::Verilate,
            tool: Tool::Verilator,
            command: Invocation::new("verilator", "."),
        };
        observe(&steps, &token, &started);
        assert_eq!(lock(&steps).running, Some(Step::Verilate));
        lock(&steps).pending = true;
        assert!(!token.is_cancelled(), "a compilação segue");
        let finished = Event::StepFinished {
            step: Step::Verilate,
            tool: Tool::Verilator,
            termination: Termination::Exited(0),
            duration_ms: 1,
        };
        observe(&steps, &token, &finished);
        assert!(token.is_cancelled(), "a execução não começa");
        assert_eq!(lock(&steps).running, None);
    }

    #[test]
    fn options_missing_from_json_take_the_watch_defaults() {
        let options: WatchOptions =
            serde_json::from_str(r#"{"command": "aurora sim --fast --watch"}"#).unwrap();
        assert_eq!(options, WatchOptions::new("aurora sim --fast --watch"));
        assert_eq!(options.report, Some(false));
        assert_eq!(options.port_values_limit, Some(0));
        // `null` é a escolha explícita: segue a chave, todos os valores, sem
        // prazo.
        let explicit: WatchOptions = serde_json::from_str(
            r#"{"command": "x", "report": null, "port_values_limit": null, "run_timeout_s": null}"#,
        )
        .unwrap();
        assert_eq!(
            (
                explicit.report,
                explicit.port_values_limit,
                explicit.run_timeout_s
            ),
            (None, None, None)
        );
    }
}
