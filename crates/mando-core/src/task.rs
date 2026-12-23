//! Tareas que un agente (o la persona) le encarga a otro agente. Cada una
//! corre en su propia sesión, que se puede mirar y a la que se le puede
//! hablar como a cualquier otra.

use crate::host::WindowRef;
use std::path::PathBuf;

/// Con esta variable sabe mando que lo llama una sesión que él abrió para
/// una tarea, y cuál.
pub const ENV_TASK: &str = "MANDO_TASK";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    /// Espera un puesto libre, o a las tareas de las que depende.
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskState::Queued => "queued",
            TaskState::Running => "running",
            TaskState::Done => "done",
            TaskState::Failed => "failed",
            TaskState::Cancelled => "cancelled",
        }
    }

    /// Lo desconocido (de una versión posterior) cuenta como fallado: no
    /// ocupa puesto ni se vuelve a lanzar solo.
    pub fn parse(text: &str) -> TaskState {
        match text {
            "queued" => TaskState::Queued,
            "running" => TaskState::Running,
            "done" => TaskState::Done,
            "cancelled" => TaskState::Cancelled,
            _ => TaskState::Failed,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TaskState::Queued => "en cola",
            TaskState::Running => "trabajando",
            TaskState::Done => "lista",
            TaskState::Failed => "falló",
            TaskState::Cancelled => "cancelada",
        }
    }

    pub fn finished(self) -> bool {
        !matches!(self, TaskState::Queued | TaskState::Running)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: i64,
    /// La sesión que la encargó, `agente:id`. `None` si fue la persona.
    pub parent: Option<String>,
    pub title: String,
    pub agent: String,
    pub model: Option<String>,
    pub role: Option<String>,
    /// El flujo del que salió y qué paso es: `desarrollo/plan`.
    pub flow: Option<String>,
    /// El encargo completo, con el rol, las skills y el formato ya puestos.
    /// Lo que entregaron las tareas de las que depende se agrega al abrirla.
    pub brief: String,
    /// Carpeta donde se pidió.
    pub cwd: PathBuf,
    /// Carpeta donde trabaja: la misma, o su copia aparte.
    pub workdir: Option<PathBuf>,
    /// Trabaja en una copia de git propia.
    pub apart: bool,
    pub branch: Option<String>,
    /// Trabaja en la carpeta de esa otra tarea.
    pub inside: Option<i64>,
    /// Las que tienen que estar listas antes.
    pub after: Vec<i64>,
    pub state: TaskState,
    pub window: Option<WindowRef>,
    /// La sesión que la hace, `agente:id`, cuando se sabe.
    pub session: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub done_at: Option<i64>,
    /// Lo que entregó.
    pub result: Option<String>,
    /// Por qué falló, si no lo dijo quien la hacía.
    pub note: Option<String>,
}

/// Lo justo de una tarea para las vistas, que releen seguido.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskMark {
    pub id: i64,
    pub agent: String,
    /// Donde trabaja.
    pub dir: PathBuf,
    pub title: String,
    pub state: TaskState,
    pub parent: Option<String>,
    pub session: Option<String>,
    pub window: Option<WindowRef>,
}

impl Task {
    /// La carpeta donde está lo que hizo.
    pub fn place(&self) -> &std::path::Path {
        self.workdir.as_deref().unwrap_or(&self.cwd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_survive_being_written_down() {
        for state in [
            TaskState::Queued,
            TaskState::Running,
            TaskState::Done,
            TaskState::Failed,
            TaskState::Cancelled,
        ] {
            assert_eq!(TaskState::parse(state.as_str()), state);
        }
        assert_eq!(TaskState::parse("algo nuevo"), TaskState::Failed);
    }
}
