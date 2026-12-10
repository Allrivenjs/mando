//! Convierte lo que se teclea fuera en lo que el programa de dentro espera
//! recibir, según los modos en que puso a su terminal.

use alacritty_terminal::term::TermMode;
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use terminput::{Encoding, KittyFlags};

/// Lo más que ocupa una tecla o un evento de ratón ya codificado.
const EVENT_MAX: usize = 64;

fn kitty_flags(mode: TermMode) -> KittyFlags {
    let pairs = [
        (TermMode::DISAMBIGUATE_ESC_CODES, KittyFlags::DISAMBIGUATE_ESCAPE_CODES),
        (TermMode::REPORT_EVENT_TYPES, KittyFlags::REPORT_EVENT_TYPES),
        (TermMode::REPORT_ALTERNATE_KEYS, KittyFlags::REPORT_ALTERNATE_KEYS),
        (TermMode::REPORT_ALL_KEYS_AS_ESC, KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES),
    ];
    pairs
        .into_iter()
        .filter(|(term, _)| mode.contains(*term))
        .fold(KittyFlags::empty(), |all, (_, kitty)| all | kitty)
}

fn encoded(event: Event, encoding: Encoding) -> Vec<u8> {
    let Ok(event) = terminput_crossterm::to_terminput(event) else {
        return Vec::new();
    };
    let mut buf = [0u8; EVENT_MAX];
    match event.encode(&mut buf, encoding) {
        Ok(len) => buf[..len].to_vec(),
        Err(_) => Vec::new(),
    }
}

fn key(key: &KeyEvent, mode: TermMode) -> Vec<u8> {
    let kitty = kitty_flags(mode);
    // Soltar una tecla solo se avisa a quien lo pidió.
    if key.kind == KeyEventKind::Release && !kitty.contains(KittyFlags::REPORT_EVENT_TYPES) {
        return Vec::new();
    }
    // Las flechas cambian de forma cuando el programa lo pide (vim, less).
    if mode.contains(TermMode::APP_CURSOR) && kitty.is_empty() && key.modifiers.is_empty() {
        let letter = match key.code {
            KeyCode::Up => Some(b'A'),
            KeyCode::Down => Some(b'B'),
            KeyCode::Right => Some(b'C'),
            KeyCode::Left => Some(b'D'),
            KeyCode::Home => Some(b'H'),
            KeyCode::End => Some(b'F'),
            _ => None,
        };
        if let Some(letter) = letter {
            return vec![0x1b, b'O', letter];
        }
    }
    // Con el teclado moderno, enter, tab y borrar a secas siguen siendo los
    // de siempre, salvo que el programa pida todas las teclas como escapes:
    // así lo hace kitty, para que se pueda seguir escribiendo en una shell
    // si el programa se cae sin deshacer lo que pidió.
    let plain = matches!(key.code, KeyCode::Enter | KeyCode::Tab | KeyCode::Backspace)
        && key.modifiers.is_empty();
    if plain && !kitty.contains(KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES) {
        return match key.kind {
            KeyEventKind::Release => Vec::new(),
            _ => encoded(press(key.code, KeyModifiers::NONE), Encoding::Xterm),
        };
    }
    // Lo que sigue lo codifica mal la biblioteca (deja un «u» suelto tras
    // RePág y AvPág, y manda F3 como si fuera la posición del cursor): va
    // como lo manda kitty.
    let number = match key.code {
        KeyCode::PageUp => Some(5),
        KeyCode::PageDown => Some(6),
        KeyCode::F(3) if !(kitty.is_empty() && key.modifiers.is_empty()) => Some(13),
        _ => None,
    };
    if let Some(number) = number {
        return numbered(number, '~', key, kitty);
    }
    // Una tecla que escribe y se mantiene pulsada sigue escribiendo.
    let writes = matches!(key.code, KeyCode::Char(_))
        && (key.modifiers - KeyModifiers::SHIFT).is_empty()
        && !kitty.contains(KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);
    let key = match (writes, key.kind) {
        (true, KeyEventKind::Repeat) => KeyEvent::new(key.code, key.modifiers),
        _ => *key,
    };
    let encoding = match kitty.is_empty() {
        true => Encoding::Xterm,
        false => Encoding::Kitty(kitty),
    };
    let bytes = encoded(Event::Key(key), encoding);
    match (bytes.is_empty(), key.code) {
        // Combinaciones sin forma clásica (ctrl+mayús+letra): kitty las
        // manda por su número, pida lo que pida el programa.
        (true, KeyCode::Char(c)) if !key.modifiers.is_empty() => {
            let lower = c.to_lowercase().next().unwrap_or(c);
            numbered(u32::from(lower), 'u', &key, kitty)
        }
        _ => bytes,
    }
}

/// `CSI número ; modificadores [: tipo de pulsación] final`, sin lo que sobre.
fn numbered(number: u32, last: char, key: &KeyEvent, kitty: KittyFlags) -> Vec<u8> {
    let bits = [(KeyModifiers::SHIFT, 1), (KeyModifiers::ALT, 2), (KeyModifiers::CONTROL, 4)];
    let modifiers: u8 =
        1 + bits.iter().filter(|(m, _)| key.modifiers.contains(*m)).map(|(_, bit)| bit).sum::<u8>();
    let kind = match key.kind {
        KeyEventKind::Press => 1,
        KeyEventKind::Repeat => 2,
        KeyEventKind::Release => 3,
    };
    let told = kind != 1 && kitty.contains(KittyFlags::REPORT_EVENT_TYPES);
    match (modifiers, told) {
        (1, false) => format!("\x1b[{number}{last}"),
        (_, false) => format!("\x1b[{number};{modifiers}{last}"),
        (_, true) => format!("\x1b[{number};{modifiers}:{kind}{last}"),
    }
    .into_bytes()
}

fn paste(text: &str, mode: TermMode) -> Vec<u8> {
    if mode.contains(TermMode::BRACKETED_PASTE) {
        // Sin escapes ni ctrl+c: lo pegado no puede cerrar el pegado ni
        // interrumpir al programa.
        let clean: String = text.chars().filter(|c| !matches!(c, '\x1b' | '\x03')).collect();
        return format!("\x1b[200~{clean}\x1b[201~").into_bytes();
    }
    text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
}

fn mouse(mouse: &MouseEvent, mode: TermMode, origin: (u16, u16)) -> Vec<u8> {
    // Solo si el programa pidió el ratón, y en la forma moderna.
    if !mode.intersects(TermMode::MOUSE_MODE) || !mode.contains(TermMode::SGR_MOUSE) {
        return Vec::new();
    }
    let wanted = match mouse.kind {
        MouseEventKind::Moved => mode.contains(TermMode::MOUSE_MOTION),
        MouseEventKind::Drag(_) => mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION),
        _ => true,
    };
    let (Some(column), Some(row)) =
        (mouse.column.checked_sub(origin.0), mouse.row.checked_sub(origin.1))
    else {
        return Vec::new();
    };
    match wanted {
        true => encoded(Event::Mouse(MouseEvent { column, row, ..*mouse }), Encoding::Xterm),
        false => Vec::new(),
    }
}

/// Si el programa de dentro quiere recibir el ratón.
pub fn wants_mouse(mode: TermMode) -> bool {
    mode.intersects(TermMode::MOUSE_MODE)
}

/// Lo que hay que escribirle al programa por ese evento. `origin` es la
/// esquina del panel donde se dibuja, para llevar el ratón a sus coordenadas.
pub fn encode(event: &Event, mode: TermMode, origin: (u16, u16)) -> Vec<u8> {
    match event {
        Event::Key(event) => key(event, mode),
        Event::Paste(text) => paste(text, mode),
        Event::Mouse(event) => mouse(event, mode, origin),
        Event::FocusGained if mode.contains(TermMode::FOCUS_IN_OUT) => b"\x1b[I".to_vec(),
        Event::FocusLost if mode.contains(TermMode::FOCUS_IN_OUT) => b"\x1b[O".to_vec(),
        _ => Vec::new(),
    }
}

/// Cuántas teclas de texto llegadas de golpe, con un salto de línea entre
/// ellas, son un pegado y no alguien tecleando.
const PASTE_MIN: usize = 6;

/// Si esta terminal avisa de un pegado en bloque. La consola de Windows
/// no: allí lo pegado llega tecla por tecla, y pedirle el aviso solo
/// ensucia lo que llega.
pub const PASTE_IS_TOLD: bool = cfg!(not(windows));

/// Lo que llegó junto de la terminal, con un pegado vuelto a juntar donde
/// llega tecla por tecla (`as_keys`). Sin esto cada salto de línea pegado
/// sería un Enter: un mensaje a medias enviado al agente.
///
/// Solo se junta si no cabe duda: todo lo que llegó son teclas de texto,
/// hay al menos un salto de línea y son bastantes para no ser de una mano.
pub fn batch(events: Vec<Event>, as_keys: bool) -> Vec<Event> {
    let Some(text) = as_keys.then(|| typed_at_once(&events)).flatten() else {
        return events;
    };
    let mut rest: Vec<Event> =
        events.into_iter().filter(|event| !matches!(event, Event::Key(_))).collect();
    rest.push(Event::Paste(text));
    rest
}

fn typed_at_once(events: &[Event]) -> Option<String> {
    let mut text = String::new();
    let (mut keys, mut lines) = (0, 0);
    for event in events {
        let Event::Key(key) = event else { continue };
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return None;
        }
        let c = match key.code {
            KeyCode::Char(c) => c,
            KeyCode::Enter => '\n',
            KeyCode::Tab => '\t',
            _ => return None,
        };
        // Windows cuenta también cuándo se suelta cada tecla.
        if key.kind == KeyEventKind::Release {
            continue;
        }
        keys += 1;
        lines += usize::from(c == '\n');
        text.push(c);
    }
    (lines > 0 && keys >= PASTE_MIN).then_some(text)
}

/// Una tecla sin más, para escribir desde el código.
pub fn press(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> Vec<Event> {
        let mut events = Vec::new();
        for c in text.chars() {
            let code = match c {
                '\n' => KeyCode::Enter,
                '\t' => KeyCode::Tab,
                c => KeyCode::Char(c),
            };
            let shift = if c.is_uppercase() { KeyModifiers::SHIFT } else { KeyModifiers::NONE };
            // Como en Windows: cada tecla, al pulsarla y al soltarla.
            events.push(Event::Key(KeyEvent::new(code, shift)));
            events.push(Event::Key(KeyEvent::new_with_kind(code, shift, KeyEventKind::Release)));
        }
        events
    }

    #[test]
    fn a_paste_that_arrives_key_by_key_is_put_back_together() {
        // Dos líneas pegadas: sin juntarlas, la primera se enviaría sola.
        let mut events = typed("Hola,\n\tmundo");
        events.insert(3, Event::FocusGained);
        assert_eq!(
            batch(events.clone(), true),
            [Event::FocusGained, Event::Paste("Hola,\n\tmundo".into())]
        );
        // Donde la terminal ya avisa de los pegados, nada se toca.
        assert_eq!(batch(events.clone(), false), events);
    }

    #[test]
    fn what_a_person_types_is_never_taken_for_a_paste() {
        // Sin salto de línea, por largo que sea: son teclas.
        let line = typed("una sola linea larga");
        assert_eq!(batch(line.clone(), true), line);
        // Un comando corto con su Enter, tecleado mientras mando dibujaba.
        let short = typed("ls\n");
        assert_eq!(batch(short.clone(), true), short);
        // Y nada que traiga una tecla que no es texto, o un atajo.
        let mut with_arrow = typed("varias\nlineas");
        with_arrow.push(press(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(batch(with_arrow.clone(), true), with_arrow);
        let mut with_shortcut = typed("varias\nlineas");
        with_shortcut.push(press(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(batch(with_shortcut.clone(), true), with_shortcut);
    }

    /// Lo que kitty manda por cada tecla en cada modo, sacado de su propio
    /// codificador (ver `tests/data/kitty_keys.py`).
    const KITTY: &str = include_str!("../tests/data/kitty_keys.tsv");

    fn code_of(key: &str, shift: bool) -> KeyCode {
        match key {
            "a" if shift => KeyCode::Char('A'),
            "a" => KeyCode::Char('a'),
            "space" => KeyCode::Char(' '),
            "enter" => KeyCode::Enter,
            "tab" if shift => KeyCode::BackTab,
            "tab" => KeyCode::Tab,
            "backspace" => KeyCode::Backspace,
            "escape" => KeyCode::Esc,
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "page_up" => KeyCode::PageUp,
            "page_down" => KeyCode::PageDown,
            "insert" => KeyCode::Insert,
            "delete" => KeyCode::Delete,
            other => KeyCode::F(other[1..].parse().unwrap()),
        }
    }

    #[test]
    fn the_mouse_reaches_a_program_in_its_own_coordinates() {
        use ratatui::crossterm::event::MouseButton;
        let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE;
        let at = |kind, modifiers| {
            let event = Event::Mouse(MouseEvent { kind, column: 13, row: 7, modifiers });
            String::from_utf8(encode(&event, mode, (10, 5))).unwrap()
        };
        let none = KeyModifiers::NONE;
        // El panel empieza en (10, 5): la celda (13, 7) es su columna 4, renglón 3.
        assert_eq!(at(MouseEventKind::Down(MouseButton::Left), none), "\x1b[<0;4;3M");
        assert_eq!(at(MouseEventKind::Up(MouseButton::Left), none), "\x1b[<0;4;3m");
        assert_eq!(at(MouseEventKind::Down(MouseButton::Right), none), "\x1b[<2;4;3M");
        assert_eq!(at(MouseEventKind::Drag(MouseButton::Left), none), "\x1b[<32;4;3M");
        assert_eq!(at(MouseEventKind::ScrollUp, none), "\x1b[<64;4;3M");
        assert_eq!(at(MouseEventKind::ScrollDown, none), "\x1b[<65;4;3M");
        assert_eq!(
            at(MouseEventKind::Down(MouseButton::Left), KeyModifiers::CONTROL),
            "\x1b[<16;4;3M"
        );
        // Pasear el ratón solo se cuenta a quien lo pidió.
        assert_eq!(at(MouseEventKind::Moved, none), "");
        let moved = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 13,
            row: 7,
            modifiers: none,
        });
        let all = mode | TermMode::MOUSE_MOTION;
        assert_eq!(String::from_utf8(encode(&moved, all, (10, 5))).unwrap(), "\x1b[<35;4;3M");
        // Quien no pidió el ratón no recibe nada, ni lo de fuera de su panel.
        assert!(encode(&moved, TermMode::empty(), (10, 5)).is_empty());
        assert!(encode(&moved, all, (20, 5)).is_empty());
    }

    #[test]
    fn a_program_gets_the_same_bytes_kitty_would_send_it() {
        let mut wrong = Vec::new();
        let mut checked = 0;
        for line in KITTY.lines().filter(|line| !line.starts_with('#')) {
            let cols: Vec<&str> = line.split('\t').collect();
            let [flags, app_cursor, key, mods, kind, hex] = cols[..] else {
                panic!("renglón raro: {line}");
            };
            let flags: u8 = flags.parse().unwrap();
            let mut mode = TermMode::empty();
            let bits = [
                (1, TermMode::DISAMBIGUATE_ESC_CODES),
                (2, TermMode::REPORT_EVENT_TYPES),
                (4, TermMode::REPORT_ALTERNATE_KEYS),
                (8, TermMode::REPORT_ALL_KEYS_AS_ESC),
            ];
            for (bit, flag) in bits {
                mode.set(flag, flags & bit != 0);
            }
            mode.set(TermMode::APP_CURSOR, app_cursor == "1");
            let mut modifiers = KeyModifiers::NONE;
            for letter in mods.chars() {
                modifiers |= match letter {
                    's' => KeyModifiers::SHIFT,
                    'c' => KeyModifiers::CONTROL,
                    _ => KeyModifiers::ALT,
                };
            }
            let kind = match kind {
                "press" => KeyEventKind::Press,
                "repeat" => KeyEventKind::Repeat,
                _ => KeyEventKind::Release,
            };
            let code = code_of(key, modifiers.contains(KeyModifiers::SHIFT));
            let event = Event::Key(KeyEvent::new_with_kind(code, modifiers, kind));
            let ours: String =
                encode(&event, mode, (0, 0)).iter().map(|b| format!("{b:02x}")).collect();
            checked += 1;
            if ours != hex {
                wrong.push(format!("{line}\t→ {ours}"));
            }
        }
        assert!(checked > 2000);
        assert!(wrong.is_empty(), "{} de {checked} distintas:\n{}", wrong.len(), wrong.join("\n"));
    }
}
