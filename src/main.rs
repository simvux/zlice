use async_recursion::async_recursion;
use crossterm::{
    ExecutableCommand, QueueableCommand,
    cursor::{self},
    event::{Event, EventStream, KeyCode, KeyEvent, KeyModifiers},
    style::{self, Color, Print, SetForegroundColor, Stylize},
    terminal::{self, Clear, ClearType},
};
use futures::{FutureExt, StreamExt};
use parser::Parser;
use std::io::{self, Write};
use tokio::sync::mpsc;
use tokio::{select, sync::mpsc::error::SendError};

use crate::parser::Element;

mod executor;
mod parser;

struct UI {
    stdout: io::Stdout,
    events: EventStream,
    line: String,

    cursor_x_offset: isize,

    win_size: (u16, u16),

    command_buffer: mpsc::Sender<executor::Command>,
}

const LINE_BUFFER_CAPACITY: usize = 100;
const PROMPT_WIDTH: u16 = 5;

#[tokio::main]
async fn main() -> io::Result<()> {
    let (command_buffer_sender, command_buffer_resc) = mpsc::channel(100);

    std::fs::remove_file("/tmp/zlice-debug-file.txt").ok();

    let mut ui = UI::init(io::stdout(), command_buffer_sender)?;

    ui.main_loop().await
}

impl Drop for UI {
    fn drop(&mut self) {
        self.stdout.flush().ok();
        terminal::disable_raw_mode().ok();
    }
}

impl UI {
    fn init(mut stdout: io::Stdout, sender: mpsc::Sender<executor::Command>) -> io::Result<Self> {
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

            cursor_x_offset: 0,

            win_size,

            command_buffer: sender,
        })
    }

    async fn main_loop(&mut self) -> io::Result<()> {
        loop {
            self.render_frame().await?;

            let event_poll = self.events.next().fuse();

            select! {
                maybe_event = event_poll => {
                    match maybe_event {
                        Some(Ok(event)) => self.handle_event(event).await?,
                        Some(Err(err)) => eprintln!("{err}"),
                        None => break Ok(()),
                    }
                }
            };
        }
    }

    async fn render_frame(&mut self) -> io::Result<()> {
        self.stdout.queue(cursor::MoveTo(0, self.win_size.1 - 1))?;

        self.stdout.queue(Clear(ClearType::CurrentLine))?;
        self.render_prompt().await?;

        let cst = Parser::new(&self.line).run();
        Self::render_cst(&mut self.stdout, &cst, Mode::Command).await?;

        self.stdout.queue(cursor::MoveTo(
            (PROMPT_WIDTH as usize + self.line.len()).strict_add_signed(self.cursor_x_offset)
                as u16,
            self.win_size.1 - 1,
        ))?;

        self.stdout.flush()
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

    async fn handle_event(&mut self, event: Event) -> io::Result<()> {
        match event {
            Event::FocusGained => todo!(),
            Event::FocusLost => todo!(),
            Event::Key(key_event) => {
                if key_event.modifiers.contains(KeyModifiers::CONTROL) {
                    self.handle_control_sequence(key_event).await
                } else if key_event.modifiers.contains(KeyModifiers::NONE) {
                    self.handle_key_code(key_event).await
                } else {
                    Ok(())
                }
            }
            Event::Paste(text) => {
                self.line += &text;
                Ok(())
            }
            Event::Resize(_, _) => todo!(),
            Event::Mouse(_) => Ok(()),
        }
    }

    async fn handle_control_sequence(&mut self, key_event: KeyEvent) -> io::Result<()> {
        todo!();
    }

    async fn handle_key_code(&mut self, key_event: KeyEvent) -> io::Result<()> {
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
                let line =
                    std::mem::replace(&mut self.line, String::with_capacity(LINE_BUFFER_CAPACITY));

                let elements = Parser::new(&line).run();

                println!("todo: construct and run command");
            }
            KeyCode::Char('\t') => {
                self.cursor_x_offset += parser::TAB_WIDTH as isize;
                self.line += "  "
            }
            KeyCode::Char(' ') => {
                // self.cursor_x_offset += 1;
                self.push(' ');
            }
            KeyCode::Char(c) => self.push(c),

            _ => {}
        }

        Ok(())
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
                "exit" => Color::Green,
                "break" => Color::Green,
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

fn debug<F: std::fmt::Display>(text: F) {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .read(true)
        .append(true)
        .create(true)
        .open("/tmp/zlice-debug-file.txt")
        .unwrap();
    writeln!(file, "{}", text).unwrap();
    file.flush().unwrap();
}
