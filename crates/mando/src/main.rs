//! mando: centro de mando para sesiones de agentes de código.

mod app;
mod clean;
mod cmd;
mod dash;
mod embed;
mod nudge;
mod pick;
mod setup;
mod side;
mod team;
mod theme;
mod tui;
mod update;
mod usage;
mod win;

use clap::{Args, Parser, Subcommand};
use mando_core::config;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "mando",
    version,
    about = "Centro de mando para sesiones de agentes de código",
    long_about = "Sin subcomando abre la interfaz. Un subcomando que mando no conoce se busca \
                  como ejecutable `mando-<nombre>` en PATH: así se agregan complementos."
)]
struct Cli {
    /// Otra instancia de mando, con su ventana y sus datos aparte: convive
    /// con la principal sin moverle ni cerrarle nada (también `$MANDO_INSTANCE`)
    #[arg(long, global = true, value_name = "NOMBRE")]
    instance: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Lista sesiones, la más reciente primero
    Ls(LsArgs),
    /// Enfoca una sesión abierta o reanuda una cerrada
    Open {
        /// Id, prefijo de id o `agente:prefijo`
        session: String,
    },
    /// Abre una sesión nueva en una carpeta
    New {
        /// Carpeta del proyecto (por defecto, la actual)
        path: Option<PathBuf>,
        /// Agente (por defecto, el de la carpeta o el de siempre: `mando agent`)
        #[arg(short, long)]
        agent: Option<String>,
    },
    /// Reabre las sesiones que estaban abiertas en el último apagado
    Restore {
        /// Solo las de este grupo
        group: Option<String>,
        /// Muestra qué se abriría, sin abrir nada
        #[arg(long)]
        dry_run: bool,
    },
    /// Resumen de tokens y costo
    Usage(UsageArgs),
    /// Borra del disco sesiones viejas, o las que se indiquen. Sin nada,
    /// muestra cuánto ocupan; antes de borrar muestra qué se iría y pregunta
    #[command(visible_alias = "limpiar")]
    Clean(CleanArgs),
    /// Muestra la pantalla de una sesión abierta
    Peek {
        session: String,
        /// Incluye el historial de la ventana, no solo lo visible
        #[arg(long)]
        all: bool,
    },
    /// Escribe texto en la terminal de una sesión abierta
    Send {
        session: String,
        text: Vec<String>,
        /// Pulsa Enter al final
        #[arg(long)]
        enter: bool,
    },
    /// Cierra sesiones abiertas, con su terminal. La conversación no se borra:
    /// se puede reanudar. Pregunta si la sesión no está quieta
    #[command(visible_alias = "cerrar")]
    Close {
        #[arg(required = true, value_name = "SESIÓN")]
        sessions: Vec<String>,
        /// Sin preguntar, aunque esté haciendo algo
        #[arg(short, long)]
        yes: bool,
    },
    /// Programa que mando escriba «continua» en una sesión abierta, a una
    /// hora o cuando el agente vuelva a tener cupo. Sin sesión, lista lo programado
    Continua(ContinuaArgs),
    /// Encarga una tarea a otro agente, que la hace en su propia sesión. Lo
    /// pueden usar los agentes mismos: `mando guia` les explica cómo
    Lanzar(LaunchArgs),
    /// Encarga los pasos de un flujo de trabajo, cada uno a su rol. Sin
    /// nombre, muestra los que hay
    Flujo {
        name: Option<String>,
        /// Qué hay que hacer; `-` lo lee de la entrada
        request: Vec<String>,
        /// Cómo se llama en la lista y en su rama (por defecto, como empieza
        /// el encargo)
        #[arg(long = "titulo", value_name = "TÍTULO")]
        title: Option<String>,
        #[arg(long, value_name = "CARPETA")]
        dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Las tareas encargadas y cómo va cada una
    #[command(args_conflicts_with_subcommands = true)]
    Equipo {
        #[command(subcommand)]
        cmd: Option<TeamCmd>,
        /// También las que terminaron hace más de un día
        #[arg(long)]
        todo: bool,
        #[arg(long)]
        json: bool,
    },
    /// Una tarea: su estado y lo que entregó
    Tarea {
        task: i64,
        /// El encargo completo que recibió
        #[arg(long)]
        encargo: bool,
        /// Lo que se ve ahora en su sesión
        #[arg(long, conflicts_with = "encargo")]
        pantalla: bool,
        #[arg(long, conflicts_with_all = ["encargo", "pantalla"])]
        json: bool,
    },
    /// Espera a que terminen las tareas y muestra lo que entregaron. Sin
    /// números, las que encargó esta sesión
    Esperar(WaitArgs),
    /// Le pide algo más a quien hizo una tarea, en su misma sesión
    Pedir {
        task: i64,
        /// Qué pedirle; `-` lo lee de la entrada
        #[arg(required = true)]
        text: Vec<String>,
    },
    /// Cancela tareas y cierra sus sesiones
    Cancelar {
        #[arg(required = true)]
        tasks: Vec<i64>,
    },
    /// Vuelve a encargar una tarea que falló o se canceló
    Reintentar { task: i64 },
    /// Entrega una tarea. Lo ejecuta el agente que la hizo, al terminar
    Listo(DoneArgs),
    /// Cómo reparte trabajo un agente con mando, y lo definido en este proyecto
    Guia {
        /// La deja como skill en este proyecto, para que los agentes la
        /// encuentren solos
        #[arg(long)]
        instalar: bool,
        /// La skill va en tu carpeta personal: vale en todos los proyectos
        #[arg(long, requires = "instalar")]
        global: bool,
    },
    /// En prueba: corre un programa dentro de mando, en un panel suyo
    /// (`mando term -- claude`). F12 sale
    Term {
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// La ventana única: la barra de sesiones y, al lado, el chat de la
    /// elegida, embebido. Cerrarla no cierra lo que corre dentro
    #[command(visible_alias = "win")]
    Ventana,
    /// Guardián de un programa embebido. Lo lanza mando: mantiene vivo el
    /// programa aunque se cierre la ventana que lo muestra
    #[command(hide = true)]
    Hold(HoldArgs),
    /// Asigna una carpeta a un grupo (sin nombre, quita la asignación)
    Group { path: PathBuf, name: Option<String> },
    /// Lista los grupos con sus conteos
    Groups,
    /// El agente con que se abre lo nuevo: el de siempre, o el de una
    /// carpeta y lo que tiene dentro. Sin nada, muestra los elegidos
    Agent {
        /// Agente que se quiere (claude, codex, agy…)
        #[arg(conflicts_with = "unset")]
        agent: Option<String>,
        /// Solo para esta carpeta y lo que tiene dentro
        #[arg(long, value_name = "CARPETA")]
        dir: Option<PathBuf>,
        /// Quita el elegido: el de la carpeta con --dir, o el de siempre
        #[arg(long)]
        unset: bool,
    },
    /// Actualiza el índice y el estado de sesiones abiertas
    Sync,
    /// Vigila en segundo plano qué sesiones están abiertas
    Watch {
        /// Segundos entre pasadas
        #[arg(long, default_value_t = 20)]
        interval: u64,
        /// Lo deja corriendo suelto de esta consola y vuelve: así arranca
        /// en Windows al iniciar la sesión, sin dejar una ventana abierta
        #[arg(long)]
        detach: bool,
    },
    /// Revisa agentes, terminal y servicio
    Doctor,
    /// Instala la última versión de mando, si hay una más nueva
    Update {
        /// Solo dice si hay una versión nueva, sin instalarla
        #[arg(long)]
        check: bool,
    },
    /// Deja listo lo de fuera del proyecto: la configuración, el vigilante
    /// y, donde hay kitty, su control remoto
    Setup {
        /// Muestra los cambios sin aplicarlos
        #[arg(long)]
        dry_run: bool,
        /// Deshace lo que hizo `setup`
        #[arg(long)]
        remove: bool,
    },
    /// Abre la ventana de mando, o la trae al frente si ya está abierta
    App,
    /// Memoria que ocupa cada agente abierto, con todo lo que lanzó
    Mem {
        #[arg(long)]
        json: bool,
    },
    /// Cuánto queda de los cupos de uso (5 horas, semana)
    Limits {
        #[arg(long)]
        json: bool,
    },
    /// Pone la barra lateral de sesiones junto a todas las sesiones abiertas
    Dock,
    /// Quita todas las barras laterales
    Undock,
    /// La barra lateral. La abre mando junto a cada sesión.
    #[command(hide = true)]
    Side {
        /// Ventana de la terminal a la que acompaña
        #[arg(long)]
        window: Option<u64>,
    },
    /// Da control sobre un kitty que ya estaba abierto. Lo lanza el propio
    /// kitty; `mando doctor` dice cómo.
    #[command(hide = true)]
    KittyBridge,
    #[command(external_subcommand)]
    External(Vec<String>),
}

#[derive(Args)]
struct LsArgs {
    /// Texto a buscar en título, carpeta, rama o id
    query: Vec<String>,
    #[arg(short, long)]
    group: Option<String>,
    #[arg(short, long)]
    agent: Option<String>,
    /// Solo las abiertas ahora
    #[arg(long)]
    live: bool,
    /// Solo las pendientes de restaurar
    #[arg(long)]
    pending: bool,
    /// Incluye las ocultas
    #[arg(long)]
    all: bool,
    /// Máximo de filas (0 = todas)
    #[arg(short = 'n', long, default_value_t = 30)]
    limit: usize,
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum TeamCmd {
    /// Los roles, formatos y flujos que valen en esta carpeta
    Definiciones,
    /// Crea `.mando/equipo.toml` en este proyecto, con ejemplos
    Iniciar,
    /// Cierra las sesiones de las tareas que ya terminaron
    Cerrar,
}

#[derive(Args)]
struct LaunchArgs {
    /// Qué hay que hacer; `-` lo lee de la entrada
    #[arg(required = true)]
    request: Vec<String>,
    /// Agente (por defecto, el que prefiera el rol o el de la carpeta)
    #[arg(short, long = "agente", alias = "agent", value_name = "AGENTE")]
    agent: Option<String>,
    /// Rol con que trabaja (`mando equipo definiciones`)
    #[arg(short, long = "rol", value_name = "ROL")]
    role: Option<String>,
    #[arg(long = "modelo", value_name = "MODELO")]
    model: Option<String>,
    /// Carpeta donde trabaja (por defecto, la actual)
    #[arg(long, value_name = "CARPETA")]
    dir: Option<PathBuf>,
    #[arg(long = "titulo", value_name = "TÍTULO")]
    title: Option<String>,
    /// Cómo entrega, en vez del formato del rol
    #[arg(long = "formato", value_name = "FORMATO")]
    format: Option<String>,
    /// Skill que aplica, por nombre o por su archivo. Se puede repetir
    #[arg(long = "skill", value_name = "SKILL")]
    skills: Vec<String>,
    /// Empieza cuando esa tarea esté lista, y recibe lo que entregó. Se puede
    /// repetir
    #[arg(long = "despues", value_name = "Nº")]
    after: Vec<i64>,
    /// Como --despues, y además trabaja en la carpeta de esa tarea
    #[arg(long = "en", value_name = "Nº", conflicts_with = "apart")]
    inside: Option<i64>,
    /// Trabaja en una copia de git propia, con su rama
    #[arg(long = "aparte")]
    apart: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct WaitArgs {
    tasks: Vec<i64>,
    /// Vuelve en cuanto termine una, no todas
    #[arg(long = "alguna")]
    any: bool,
    /// Segundos que espera como mucho antes de decir cómo van
    #[arg(long, default_value_t = 100, value_name = "SEGUNDOS")]
    max: u64,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct DoneArgs {
    /// El número de la tarea y lo que entregas; `-` lo lee de la entrada
    #[arg(required = true)]
    words: Vec<String>,
    /// No se pudo terminar: el texto dice por qué
    #[arg(long = "fallo")]
    failed: bool,
}

#[derive(Args)]
struct ContinuaArgs {
    /// Id, prefijo de id o `agente:prefijo` de una sesión abierta; `.` es la
    /// sesión desde la que se llama (`! mando continua .` escrito en el chat)
    session: Option<String>,
    /// Una hora (03:30), un plazo (+2h, +45m) o `cupo`: cuando el agente
    /// vuelva a tener cupo. Sin nada, `cupo`
    when: Option<String>,
    /// Otro texto, en vez del de la configuración (`[continua] text`)
    #[arg(long)]
    text: Option<String>,
    /// Quita lo programado para esa sesión
    #[arg(long)]
    cancel: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct CleanArgs {
    /// Sesiones a borrar: id, prefijo de id o `agente:prefijo`
    #[arg(conflicts_with_all = ["older_than", "dir", "unlisted", "agent"])]
    sessions: Vec<String>,
    /// Las que llevan más de ese tiempo sin actividad: 30d, 8w, 6m (meses), 1y
    #[arg(long, value_name = "TIEMPO")]
    older_than: Option<String>,
    /// Solo las de este agente
    #[arg(short, long)]
    agent: Option<String>,
    /// Solo las de esta carpeta y las de dentro
    #[arg(long, value_name = "CARPETA")]
    dir: Option<PathBuf>,
    /// También lo que mando no lista: corridas automáticas, subagentes
    /// sueltos, archivos vacíos y carpetas ignoradas
    #[arg(long, requires = "older_than", conflicts_with = "dir")]
    unlisted: bool,
    /// Muestra qué se borraría, sin borrar ni preguntar
    #[arg(long)]
    dry_run: bool,
    /// Borra sin preguntar
    #[arg(short = 'y', long, conflicts_with = "dry_run")]
    yes: bool,
}

#[derive(Args)]
struct UsageArgs {
    /// Cómo agrupar
    #[arg(long, value_enum, default_value = "group")]
    by: usage::By,
    /// Período: hoy, 7d, 30d o todo
    #[arg(long, default_value = "7d")]
    since: String,
    #[arg(short, long)]
    group: Option<String>,
    #[arg(short, long)]
    agent: Option<String>,
    #[arg(long)]
    json: bool,
}

/// Rust arranca ignorando SIGPIPE, y entonces `mando ls | head` termina con
/// un pánico al escribir en una tubería que ya se cerró. Los comandos que
/// solo imprimen vuelven al manejo normal: terminan en silencio, como
/// cualquier otro. Los que hablan por sockets (el puente de kitty, el
/// vigilante, las vistas) se quedan como están: ahí un corte es un error que
/// se maneja, no una razón para morir.
fn quiet_on_closed_pipe(cmd: &Cmd) {
    let prints = matches!(
        cmd,
        Cmd::Ls(_)
            | Cmd::Usage(_)
            | Cmd::Mem { .. }
            | Cmd::Limits { .. }
            | Cmd::Groups
            | Cmd::Continua(_)
            | Cmd::Doctor
            | Cmd::Equipo { cmd: None | Some(TeamCmd::Definiciones), .. }
            | Cmd::Tarea { .. }
            | Cmd::Guia { instalar: false, .. }
            | Cmd::Peek { .. }
            | Cmd::Setup { dry_run: true, .. }
            | Cmd::Clean(CleanArgs { dry_run: true, .. })
    );
    #[cfg(unix)]
    if prints {
        // SAFETY: solo cambia la disposición de SIGPIPE a la que trae el
        // sistema, antes de crear ningún hilo.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    // En Windows no hay esa señal: escribir en una tubería cerrada es un
    // error como cualquier otro.
    #[cfg(not(unix))]
    let _ = prints;
}

#[derive(Args)]
pub struct HoldArgs {
    /// Carpeta donde deja su socket
    #[arg(long)]
    pub dir: PathBuf,
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    #[arg(long, default_value = "")]
    pub title: String,
    #[arg(long)]
    pub tag: Option<String>,
    #[arg(long)]
    pub group: Option<String>,
    #[arg(long, default_value_t = 110)]
    pub cols: u16,
    #[arg(long, default_value_t = 32)]
    pub rows: u16,
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}

fn main() -> ExitCode {
    // Antes de lanzar nada: lo heredado de quien lanzó a mando se queda aquí.
    mando_core::util::keep_what_was_inherited();
    let cli = Cli::parse();
    if let Some(cmd) = &cli.cmd {
        quiet_on_closed_pipe(cmd);
    }
    // Antes de leer nada: de la instancia dependen la configuración, los
    // datos y qué ventanas son de este mando.
    let named = cli
        .instance
        .clone()
        .or_else(|| std::env::var(config::ENV_INSTANCE).ok())
        .filter(|name| !name.is_empty());
    if let Some(name) = &named
        && !config::valid_instance(name)
    {
        eprintln!(
            "mando: `{name}` no sirve como nombre de instancia: usa hasta 24 letras \
             minúsculas, dígitos, `-` o `_`"
        );
        return ExitCode::from(2);
    }
    config::set_instance(named);
    let result = match cli.cmd {
        None => cmd::tui(),
        Some(Cmd::Ls(args)) => cmd::ls(args),
        Some(Cmd::Open { session }) => cmd::open(&session),
        Some(Cmd::New { path, agent }) => cmd::new(path, agent),
        Some(Cmd::Restore { group, dry_run }) => cmd::restore(group.as_deref(), dry_run),
        Some(Cmd::Usage(args)) => cmd::usage(args),
        Some(Cmd::Clean(args)) => clean::run(args),
        Some(Cmd::Peek { session, all }) => cmd::peek(&session, all),
        Some(Cmd::Send { session, text, enter }) => cmd::send(&session, &text.join(" "), enter),
        Some(Cmd::Close { sessions, yes }) => cmd::close(&sessions, yes),
        Some(Cmd::Continua(args)) => cmd::continua(args),
        Some(Cmd::Lanzar(args)) => team::launch(args),
        Some(Cmd::Flujo { name, request, title, dir, json }) => {
            team::flow(name.as_deref(), &request, title.as_deref(), dir.as_deref(), json)
        }
        Some(Cmd::Equipo { cmd, todo, json }) => team::team(cmd, todo, json),
        Some(Cmd::Tarea { task, pantalla: true, .. }) => team::screen(task),
        Some(Cmd::Tarea { task, encargo, json, .. }) => team::show(task, encargo, json),
        Some(Cmd::Esperar(args)) => team::wait(args),
        Some(Cmd::Pedir { task, text }) => team::ask(task, &text),
        Some(Cmd::Cancelar { tasks }) => team::cancel(&tasks),
        Some(Cmd::Reintentar { task }) => team::retry(task),
        Some(Cmd::Listo(args)) => team::done(args),
        Some(Cmd::Guia { instalar, global }) => team::guide(instalar, global),
        Some(Cmd::Term { command }) => embed::run(&command),
        Some(Cmd::Ventana) => win::run(),
        Some(Cmd::Hold(args)) => cmd::hold(args),
        Some(Cmd::Group { path, name }) => cmd::group(&path, name.as_deref()),
        Some(Cmd::Groups) => cmd::groups(),
        Some(Cmd::Update { check }) => update::run(check),
        Some(Cmd::Agent { agent, dir, unset }) => {
            cmd::agent(agent.as_deref(), dir.as_deref(), unset)
        }
        Some(Cmd::Sync) => cmd::sync(),
        Some(Cmd::Watch { interval, detach }) => cmd::watch(interval, detach),
        Some(Cmd::Doctor) => cmd::doctor(),
        Some(Cmd::Setup { dry_run, remove }) => setup::run(dry_run, remove),
        Some(Cmd::App) => cmd::app(),
        Some(Cmd::Mem { json }) => cmd::mem(json),
        Some(Cmd::Limits { json }) => cmd::limits(json),
        Some(Cmd::Dock) => cmd::dock(),
        Some(Cmd::Undock) => cmd::undock(),
        Some(Cmd::Side { window }) => side::run(window),
        #[cfg(unix)]
        Some(Cmd::KittyBridge) => mando_hosts::kitty_bridge::run(),
        #[cfg(not(unix))]
        Some(Cmd::KittyBridge) => Err(anyhow::anyhow!("kitty no existe en este sistema")),
        Some(Cmd::External(args)) => cmd::external(&args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mando: {e:#}");
            ExitCode::FAILURE
        }
    }
}
