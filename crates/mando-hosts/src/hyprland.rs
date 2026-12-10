//! Ayuda opcional de Hyprland: llevar el foco del escritorio a una ventana.
//!
//! kitty puede cambiar de pestaña, pero en Wayland no puede traerse al frente
//! por su cuenta; eso lo hace el compositor.

use mando_core::util::which;
use serde::Deserialize;
use std::process::Command;

pub fn available() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() && which("hyprctl").is_some()
}

#[derive(Deserialize)]
struct Client {
    address: String,
    pid: i64,
    title: String,
}

fn hyprctl(args: &[&str]) -> Option<String> {
    let out = Command::new("hyprctl").args(args).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Proceso dueño de la ventana que tiene el foco del escritorio.
pub fn active_pid() -> Option<u32> {
    if !available() {
        return None;
    }
    #[derive(Deserialize)]
    struct Active {
        pid: i64,
    }
    let json = hyprctl(&["activewindow", "-j"])?;
    let active: Active = serde_json::from_str(&json).ok()?;
    u32::try_from(active.pid).ok().filter(|pid| *pid > 0)
}

/// Elige la ventana del proceso: la de título igual a la pista, o la primera.
fn pick<'a>(clients: &'a [Client], pid: u32, title_hint: Option<&str>) -> Option<&'a Client> {
    let mut own = clients.iter().filter(|c| c.pid == i64::from(pid));
    let first = own.next()?;
    let by_title =
        title_hint.and_then(|t| std::iter::once(first).chain(own).find(|c| c.title == t));
    Some(by_title.unwrap_or(first))
}

/// Enfoca una ventana del proceso `pid`. Un proceso de kitty puede tener
/// varias ventanas; `title_hint` es el título de la que se busca.
pub fn focus_window_of(pid: u32, title_hint: Option<&str>) -> bool {
    if !available() {
        return false;
    }
    let Some(json) = hyprctl(&["clients", "-j"]) else {
        return false;
    };
    let Ok(clients) = serde_json::from_str::<Vec<Client>>(&json) else {
        return false;
    };
    let Some(client) = pick(&clients, pid, title_hint) else {
        return false;
    };
    // hyprctl siempre sale con 0; el resultado se lee en su salida.
    let ok = |out: Option<String>| out.is_some_and(|o| o.trim() == "ok");
    let lua = format!(r#"hl.dsp.focus({{ window = "address:{}" }})"#, client.address);
    ok(hyprctl(&["dispatch", &lua]))
        // Sintaxis de las versiones anteriores a la configuración en Lua.
        || ok(hyprctl(&["dispatch", "focuswindow", &format!("address:{}", client.address)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(address: &str, pid: i64, title: &str) -> Client {
        Client { address: address.into(), pid, title: title.into() }
    }

    #[test]
    fn picks_by_title_then_first_of_the_process() {
        let clients = [
            client("0x1", 7, "otra"),
            client("0x2", 9, "uno"),
            client("0x3", 9, "dos"),
            client("0x4", 9, "dos"),
        ];
        assert_eq!(pick(&clients, 9, Some("dos")).unwrap().address, "0x3");
        assert_eq!(pick(&clients, 9, Some("no está")).unwrap().address, "0x2");
        assert_eq!(pick(&clients, 9, None).unwrap().address, "0x2");
        assert!(pick(&clients, 5, None).is_none());
    }
}
