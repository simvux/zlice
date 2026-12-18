use crate::debug;
use crate::engine;
use crate::parser::{self, Element, Parser};
use async_recursion::async_recursion;
use crossterm::{
    ExecutableCommand, QueueableCommand,
    cursor::{self},
    event::{Event, EventStream, KeyCode, KeyEvent, KeyModifiers},
    style::{Color, Print, SetForegroundColor},
    terminal::{self, Clear, ClearType},
};
use futures::{FutureExt, StreamExt};
use iced_x86::Formatter;
use iced_x86::FormatterOptions;
use iced_x86::IntelFormatter;
use std::io::{self, Write};
use std::sync::Arc;
use tokio::select;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::SendError;

const LINE_BUFFER_CAPACITY: usize = 100;
const PROMPT_WIDTH: u16 = 5;
const PROMPT_HEIGHT: u16 = 2;

pub type PanelBuffer = Arc<Mutex<String>>;

pub enum Command {
    Debug(String),
    ChildStateUpdate(engine::DataPackage),
    Damage,
}

pub struct UI {
    stdout: io::Stdout,
    events: EventStream,
    line: String,
    statusline: String,

    win_size: (u16, u16), // (columns, rows)
    cursor_x_offset: isize,

    // Vertically tiled panels
    panels: Vec<Panel>,
    damaged: bool,

    data_package: Option<engine::DataPackage>,
    debug_buffer: Option<PanelBuffer>,

    last_command: Option<engine::Command>,

    command_buffer: mpsc::Receiver<Command>,

    to_engine: mpsc::Sender<engine::Command>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Size {
    Shrink,
    Fill,
}

const PANEL_LIST: &str = "debug, registers, stack, dissassembly";

#[derive(Debug)]
struct Panel {
    title: String,
    size: Size,
    content: PanelContent,
}

#[derive(Debug)]
enum PanelContent {
    Raw(PanelBuffer),
    Registers,
    Assembly,
}

impl Panel {
    fn debug() -> (Arc<Mutex<String>>, Self) {
        let content = Arc::new(Mutex::new(String::new()));
        (
            content.clone(),
            Self {
                title: "debug".into(),
                size: Size::Fill,
                content: PanelContent::Raw(content),
            },
        )
    }

    fn regs() -> Self {
        Self {
            title: "registers".into(),
            size: Size::Shrink,
            content: PanelContent::Registers,
        }
    }

    fn asm() -> Self {
        Self {
            title: "assembly".into(),
            size: Size::Shrink,
            content: PanelContent::Assembly,
        }
    }
}

impl Drop for UI {
    fn drop(&mut self) {
        self.stdout.flush().ok();
        terminal::disable_raw_mode().ok();
    }
}

enum Action {
    Command,
    Exit,
    None,
}

impl UI {
    pub fn init(
        mut stdout: io::Stdout,
        command_buffer: mpsc::Receiver<Command>,
        to_engine: mpsc::Sender<engine::Command>,
    ) -> io::Result<Self> {
        // Ensure raw mode is disabled *before* Rust backtrace printout
        let default_panic = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            terminal::disable_raw_mode().ok();
            println!("\n");
            default_panic(info)
        }));

        terminal::enable_raw_mode()?;

        stdout
            .execute(terminal::Clear(terminal::ClearType::All))?
            .execute(cursor::SetCursorStyle::SteadyBar)?;

        let win_size = terminal::size().unwrap();

        Ok(Self {
            stdout,
            events: EventStream::new(),
            line: String::with_capacity(LINE_BUFFER_CAPACITY),
            statusline: String::new(),

            win_size,
            cursor_x_offset: 0,

            panels: vec![],
            damaged: true,

            command_buffer,

            last_command: None,

            data_package: None,
            debug_buffer: None,

            to_engine,
        })
    }

    pub fn add_debug_panel(&mut self) -> Arc<Mutex<String>> {
        let (buf, panel) = Panel::debug();
        self.panels.push(panel);
        buf
    }

    pub fn add_regs_panel(&mut self) {
        let panel = Panel::regs();
        self.panels.push(panel);
    }

    pub fn add_asm_panel(&mut self) {
        let panel = Panel::asm();
        self.panels.push(panel);
    }

    pub async fn main_loop(&mut self) -> io::Result<()> {
        let mut cst = parser::CST::new();

        self.add_regs_panel();
        self.add_asm_panel();
        // self.add_debug_panel();

        loop {
            self.render_frame().await?;

            let ui_poll = self.events.next().fuse();

            select! {
                command = self.command_buffer.recv() => {
                    match command {
                        Some(command) => self.handle_command(command).await,
                        None => break Ok(()),
                    }
                },
                maybe_event = ui_poll => {
                    match maybe_event {
                        Some(Ok(event)) => {
                            let action = self.handle_term_event(event).await?;

                            match action {
                                Action::Command => {
                                     self.parse_and_send_engine_command().await;

                                },
                                Action::Exit => break Ok(()),
                                Action::None => {},
                            }
                        },
                        Some(Err(err)) => eprintln!("{err}"),
                        None => break Ok(()),
                    }
                }
            };
        }
    }

    async fn send_engine_command(
        &mut self,
        cmd: engine::Command,
    ) -> Result<(), SendError<engine::Command>> {
        self.last_command = Some(cmd.clone());
        let result = self.to_engine.send(cmd).await;

        self.line = String::with_capacity(LINE_BUFFER_CAPACITY);

        result
    }

    async fn parse_and_send_engine_command<'s>(&mut self) {
        let cst = Parser::new(&self.line).run();

        match cst.as_slice() {
            [] => {
                if let Some(last_command) = self.last_command.clone() {
                    self.to_engine.send(last_command).await.unwrap();
                }
            }
            [parser::Element::Word("run")] => {
                let args = self.line.get(4..).unwrap_or("");

                self.send_engine_command(engine::Command::Run {
                    args: args.to_string(),
                })
                .await
                .unwrap();
            }
            [parser::Element::Word("step"), params @ ..] => {
                let steps = match params {
                    [parser::Element::Number(_, steps)] if steps.is_positive() => *steps as usize,
                    [] => 1,
                    _ => {
                        let offset = "step".len();
                        self.statusline =
                            status_error(offset + 1..offset + 2, "invalid step count");

                        return;
                    }
                };

                self.send_engine_command(engine::Command::Step(steps))
                    .await
                    .unwrap();
            }
            [parser::Element::Word("break"), params @ ..] => {
                if params.is_empty() {
                    let offset = "break".len();
                    self.statusline =
                        status_error(offset + 1..offset + 2, "missing argument: address/query");
                }

                let mut offset = 0;
                for param in params {
                    match param {
                        parser::Element::Whitespace(len) => {
                            offset += len;
                            continue;
                        }
                        parser::Element::Number(_, n) if n.is_positive() => {
                            self.to_engine
                                .send(engine::Command::Breakpoint(*n as usize))
                                .await
                                .expect("engine unexpectedly shut down");
                        }
                        parser::Element::Claused(['{', '}'], query) => {
                            self.statusline =
                                status_error(offset..offset + 1, "queries are unmimplemented");

                            return;
                        }
                        _ => {
                            self.statusline =
                                status_error(offset..offset + 1, "invalid address/query");

                            return;
                        }
                    }
                }

                self.line = String::with_capacity(LINE_BUFFER_CAPACITY);
            }
            [parser::Element::Word("exit"), ..] => {
                self.command_buffer.close();
            }
            [
                parser::Element::Word("panel"),
                parser::Element::Whitespace(_),
                parser::Element::Word(kind),
                params @ ..,
            ] => match *kind {
                "debug" => {
                    if !params.is_empty() {
                        self.statusline = "command expects 0 parameters".into();
                        return;
                    }

                    let str = self.add_debug_panel();
                    self.debug_buffer = Some(str);

                    self.line = String::with_capacity(LINE_BUFFER_CAPACITY);
                }
                "registers" => {
                    if !params.is_empty() {
                        self.statusline = "command expects 0 parameters".into();
                        return;
                    }

                    self.add_regs_panel();
                    self.line = String::with_capacity(LINE_BUFFER_CAPACITY);
                }
                _ => {
                    let offset = "panel ".len();
                    self.statusline =
                        status_error(offset..offset + kind.len(), &format!("{PANEL_LIST}"));
                }
            },
            [parser::Element::Word(word), ..] => {
                self.statusline = status_error(0..word.len(), "unrecognised command");
            }
            _ => todo!(),
        }
    }

    async fn handle_command(&mut self, command: Command) {
        match command {
            Command::Debug(str) => {
                if let Some(buf) = &self.debug_buffer {
                    // TODO: `debug_buffer` nolonger needs to be a mutex
                    let mut buf = buf.lock().await;
                    buf.push_str(&str);
                    buf.push('\n');
                    self.damaged = true;
                }
            }
            Command::ChildStateUpdate(data) => {
                self.data_package = Some(data);
            }
            Command::Damage => self.damaged = true,
        }
    }

    async fn render_frame(&mut self) -> io::Result<()> {
        if self.damaged {
            self.stdout.queue(Clear(ClearType::All))?;
            self.stdout.queue(cursor::MoveTo(0, 0))?;

            self.render_panels().await?;
        } else {
            self.stdout.queue(Clear(ClearType::CurrentLine))?;
        }

        self.stdout.queue(cursor::MoveTo(0, self.win_size.1 - 2))?;
        self.render_prompt().await?;

        let cst = Parser::new(&self.line).run();
        Self::render_cst(&mut self.stdout, &cst, Mode::Command).await?;

        self.stdout
            .queue(cursor::MoveTo(0, self.win_size.1 - 1))?
            .queue(SetForegroundColor(Color::DarkRed))?
            .queue(Print(&self.statusline))?
            .queue(SetForegroundColor(Color::Reset))?;

        self.stdout.queue(cursor::MoveTo(
            (PROMPT_WIDTH as usize + self.line.len()).strict_add_signed(self.cursor_x_offset)
                as u16,
            self.win_size.1 - 2,
        ))?;

        self.stdout.flush()
    }

    async fn render_panels(&mut self) -> io::Result<()> {
        let mut row = 0;
        let mut shrunk_panel_count = 0;

        // Render shrinking panels first
        for i in 0..self.panels.len() {
            if self.panels[i].size != Size::Shrink {
                continue;
            }

            // TODO: Currently this is implemented without scrollback. Is that alright?

            self.stdout.queue(cursor::MoveTo(0, row))?;

            self.render_border(i)?;
            row += 1;

            let panel = &self.panels[i];

            match &panel.content {
                PanelContent::Raw(raw) => {
                    let content = raw.lock().await;

                    for (i, line) in content.lines().enumerate() {
                        self.stdout.queue(cursor::MoveTo(0, row))?;
                        self.stdout.queue(Print(line))?;
                        row += 1;
                    }
                }
                PanelContent::Assembly => {
                    let mut formatter = IntelFormatter::new();
                    formatter.options_mut().set_hex_prefix("0x");
                    formatter.options_mut().set_uppercase_hex(false);
                    formatter.options_mut().set_leading_zeros(false);
                    formatter.options_mut().set_branch_leading_zeros(false);
                    formatter
                        .options_mut()
                        .set_displacement_leading_zeros(false);

                    if let Some(data) = &self.data_package {
                        let mut buf = String::new();

                        for (i, ins) in data.assembly.iter().enumerate() {
                            self.stdout.queue(cursor::MoveTo(0, row))?;
                            formatter.format(ins, &mut buf);

                            let addr_color = if i == engine::ASSEMBLY_ADJECENT_INSTRUCTIONS {
                                Color::Magenta
                            } else {
                                Color::Cyan
                            };

                            self.stdout
                                .queue(SetForegroundColor(addr_color))?
                                .queue(Print(&format_args!("0x{:x?} ", ins.ip())))?
                                .queue(SetForegroundColor(Color::Reset))?
                                .queue(Print(&buf))?;

                            buf.clear();
                            row += 1;
                        }
                    }
                }
                PanelContent::Registers => {
                    let regs: [(
                        &str,
                        fn(&nix::libc::user_regs_struct) -> nix::libc::c_ulonglong,
                    ); _] = [
                        ("rax", |r| r.rax),
                        ("rbx", |r| r.rbx),
                        ("rcx", |r| r.rcx),
                        ("rdx", |r| r.rdx),
                        ("rsi", |r| r.rsi),
                        ("rdi", |r| r.rdi),
                        ("rip", |r| r.rip),
                        ("r8", |r| r.r8),
                        ("r9", |r| r.r9),
                        ("r10", |r| r.r10),
                        ("r11", |r| r.r11),
                        ("r12", |r| r.r12),
                        ("r13", |r| r.r13),
                        ("r14", |r| r.r14),
                    ];

                    let largest = regs.iter().map(|(name, _)| name.len()).max().unwrap();

                    if let Some(data) = &self.data_package {
                        for (name, getter) in regs.into_iter() {
                            self.stdout.queue(cursor::MoveTo(0, row))?;

                            let value = getter(&data.regs);

                            let padding = 5 + (largest - name.len());

                            self.stdout
                                .queue(SetForegroundColor(Color::Cyan))?
                                .queue(Print(name))?
                                .queue(SetForegroundColor(Color::Reset))?
                                .queue(Print(format!("{}0x{value:x?}", " ".repeat(padding))))?;

                            row += 1;
                        }
                    }
                }
            }

            shrunk_panel_count += 1;
        }

        if self.panels.len() == shrunk_panel_count {
            // Prevent division by zero
            return Ok(());
        }

        let fill_panel_size = (self.win_size.1 - PROMPT_HEIGHT - row)
            / (self.panels.len() - shrunk_panel_count) as u16;

        // Render vertically filling panels evenly
        for i in 0..self.panels.len() {
            if self.panels[i].size != Size::Fill {
                continue;
            }

            row = fill_panel_size * (i as u16);
            self.stdout.queue(cursor::MoveTo(0, row))?;
            if i + shrunk_panel_count != 0 {
                self.render_border(i)?;
                row += 1;
            }

            let panel = &self.panels[i];

            match &panel.content {
                PanelContent::Raw(raw) => {
                    let content = raw.lock().await;

                    for line in content.lines().rev().take(fill_panel_size as usize) {
                        self.stdout.queue(cursor::MoveTo(0, row))?;
                        self.stdout.queue(Print(line))?;
                        row += 1;
                    }
                }
                PanelContent::Assembly | PanelContent::Registers => {
                    // TODO: Check if it'd be nicer to move `Size` to a field under `PanelContent` kinds
                    unreachable!();
                }
            }
        }

        Ok(())
    }

    fn render_border(&mut self, panel_index: usize) -> io::Result<()> {
        const RIGHT_PADDING: usize = 5;

        let title = &self.panels[panel_index].title;
        let left_padding = (self.win_size.0 as usize)
            .checked_sub(title.len())
            .and_then(|n| n.checked_sub(RIGHT_PADDING))
            .and_then(|n| n.checked_sub(2))
            .unwrap_or(1);

        self.stdout.queue(SetForegroundColor(Color::DarkGrey))?;
        let border = format!(
            "{} {} {}",
            "─".repeat(left_padding),
            title,
            "─".repeat(RIGHT_PADDING)
        );
        self.stdout.queue(Print(border))?;
        self.stdout
            .queue(SetForegroundColor(Color::Reset))
            .map(|_| ())
    }

    #[async_recursion]
    async fn render_cst<'s>(
        stdout: &mut io::Stdout,
        elems: &[Element<'s>],
        mode: Mode,
    ) -> io::Result<bool> {
        for x in elems {
            match x {
                Element::Symbol(text) | Element::Word(text) => {
                    let color = mode.color(text);

                    stdout
                        .queue(SetForegroundColor(color))?
                        .queue(Print(text))?
                        .queue(SetForegroundColor(Color::Reset))?;
                }
                Element::Number(raw, _) => {
                    stdout.queue(Print(raw))?;
                }
                Element::Whitespace(len) => {
                    let mut len = *len;
                    while len > 0 {
                        stdout.queue(Print(' '))?;
                        len -= 1;
                    }
                }
                Element::Claused([start, end], elements) => {
                    stdout.queue(Print(*start))?;
                    let ok = Self::render_cst(stdout, elements, Mode::Query).await?;
                    if !ok {
                        return Ok(false);
                    }
                    stdout.queue(Print(*end))?;
                }
                Element::Error { error, excess } => match error {
                    parser::Error::Unexpected(_, text) => {
                        stdout
                            .queue(SetForegroundColor(Color::Red))?
                            .queue(Print(text))?
                            .queue(SetForegroundColor(Color::Reset))?
                            .queue(Print(excess))?;

                        return Ok(false);
                    }
                    parser::Error::Unmatched(token) => {
                        let text = match token {
                            parser::Token::CurlyClose => '{',
                            parser::Token::ParenClose => '(',
                            _ => unreachable!("unknown clause: {token:?}"),
                        };

                        stdout
                            .queue(SetForegroundColor(Color::Red))?
                            .queue(Print(text))?
                            .queue(SetForegroundColor(Color::Reset))?
                            .queue(Print(excess))?;

                        return Ok(false);
                    }
                },
            }
        }

        Ok(true)
    }

    async fn render_prompt(&mut self) -> io::Result<()> {
        assert_eq!(
            PROMPT_WIDTH, 5,
            "please update prompt width to match that of prompt"
        );

        self.stdout
            .queue(Print("\r"))?
            .queue(SetForegroundColor(Color::Magenta))?
            .queue(Print("z"))?
            .queue(SetForegroundColor(Color::Reset))?
            .queue(Print(" >> "))
            .map(|_| ())
    }

    async fn handle_term_event(&mut self, event: Event) -> io::Result<Action> {
        match event {
            Event::FocusGained => todo!(),
            Event::FocusLost => todo!(),
            Event::Key(key_event) => {
                if key_event.modifiers.contains(KeyModifiers::CONTROL) {
                    self.handle_control_sequence(key_event).await
                } else if key_event.modifiers.contains(KeyModifiers::NONE) {
                    self.handle_key_code(key_event).await
                } else {
                    Ok(Action::None)
                }
            }
            Event::Paste(text) => {
                self.line += &text;
                Ok(Action::None)
            }
            Event::Resize(colums, rows) => {
                self.win_size = (colums, rows);
                Ok(Action::None)
            }
            Event::Mouse(_) => Ok(Action::None),
        }
    }

    async fn handle_control_sequence(&mut self, key_event: KeyEvent) -> io::Result<Action> {
        match key_event.code {
            KeyCode::Char('c') => Ok(Action::Exit),
            _ => Ok(Action::None),
        }
    }

    async fn handle_key_code(&mut self, key_event: KeyEvent) -> io::Result<Action> {
        debug(format!("{:?}", key_event));

        match key_event.code {
            KeyCode::Backspace => {
                self.pop();
            }
            KeyCode::Left => {
                self.cursor_x_offset -= 1;
            }
            KeyCode::Right => {
                if self.cursor_x_offset < 0 {
                    self.cursor_x_offset += 1;
                }
            }
            KeyCode::Enter => {
                return Ok(Action::Command);
            }
            KeyCode::Char('\t') => {
                self.statusline.clear();
                self.cursor_x_offset += parser::TAB_WIDTH as isize;
                self.line += "  "
            }
            KeyCode::Char(' ') => {
                self.statusline.clear();
                self.push(' ');
            }
            KeyCode::Char(c) => {
                self.statusline.clear();
                self.push(c)
            }

            _ => {}
        }

        Ok(Action::None)
    }

    fn push(&mut self, text: impl ToString) {
        let at = self.line.len().strict_add_signed(self.cursor_x_offset);
        self.line.insert_str(at, &text.to_string());
    }

    fn pop(&mut self) {
        if self.cursor_x_offset == 0 {
            self.line.pop();
        } else {
            let at = self.line.len().strict_add_signed(self.cursor_x_offset - 1);
            self.line.remove(at);
        }
    }
}

enum Mode {
    Command,
    Query,
}

impl Mode {
    fn color(&self, text: &str) -> Color {
        // TODO: Initialise once and reuse
        let binary_symbol_regex = regex::Regex::new("[A-Za-z_][A-Za-z0-9_]*").unwrap();

        match self {
            Mode::Command => match text {
                "exit" | "break" | "run" | "panel" => Color::Green,
                _ => Color::Red,
            },
            Mode::Query => match text {
                "*" => Color::Blue,
                text if binary_symbol_regex.is_match(text) => Color::Reset,
                _ => Color::Red,
            },
        }
    }
}

fn status_error(span: logos::Span, msg: &str) -> String {
    format!(
        "{}{} {msg}",
        " ".repeat(PROMPT_WIDTH as usize + span.start),
        "^".repeat(span.len())
    )
}
