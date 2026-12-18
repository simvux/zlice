use crate::debug;
use crate::ui;
use iced_x86::{Decoder, DecoderOptions, Formatter, Instruction, IntelFormatter};
use nix::sys::ptrace::{self, AddressType};
use nix::sys::signal::Signal;
use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use tokio::sync::mpsc;

#[derive(Clone)]
pub enum Command {
    Run { args: String },
    Step(usize),
    Breakpoint(usize),
}

pub struct Engine {
    file: PathBuf,
    executor: Option<Executor>,
    command_buffer: mpsc::Receiver<Command>,

    to_ui: mpsc::Sender<ui::Command>,
}

impl Engine {
    pub fn new(
        file: PathBuf,
        command_buffer: mpsc::Receiver<Command>,
        to_ui: mpsc::Sender<ui::Command>,
    ) -> Self {
        Engine {
            file,
            executor: None,
            command_buffer,

            to_ui,
        }
    }

    pub async fn run(mut self) {
        loop {
            let Some(command) = self.command_buffer.recv().await else {
                return;
            };

            // TODO: Is it safe to fork inside of a tokio task?
            match command {
                Command::Run { args } => self.cmd_run(args).await,
                Command::Step(n) => self.cmd_step(n).await,
                Command::Breakpoint(addr) => self.cmd_breakpoint(addr as AddressType),
            }
        }
    }

    async fn debug(&mut self, v: impl ToString) {
        self.to_ui
            .send(ui::Command::Debug(v.to_string()))
            .await
            .ok();
    }

    #[allow(unreachable_code)]
    async fn cmd_run(&mut self, args: String) {
        self.debug(&format!("Starting process {}", self.file.display()))
            .await;

        // TODO: Use unsafe more appropriately
        unsafe {
            match nix::unistd::fork().unwrap() {
                nix::unistd::ForkResult::Child => {
                    if !args.is_empty() {
                        unimplemented!("argument passing");
                    }
                    let path = CString::new(self.file.as_os_str().as_bytes()).unwrap();

                    nix::sys::ptrace::traceme().unwrap();
                    let args: &[&CStr] = &[path.as_c_str()];
                    nix::unistd::execv(&path, args).unwrap();
                }
                nix::unistd::ForkResult::Parent { child: pid } => {
                    self.executor = Some(Executor::new(pid));
                    debug(format!("child now exists: {pid}"));

                    let status = nix::sys::wait::waitpid(pid, None).unwrap();
                    debug(format!("{:?}", status));

                    let executor = self.executor.as_mut().unwrap();
                    let data = executor.create_data_package();

                    self.debug(&format!("{:#?}", &data.regs)).await;

                    self.to_ui
                        .send(ui::Command::ChildStateUpdate(data))
                        .await
                        .unwrap();
                }
            }
        }
    }

    async fn cmd_step(&mut self, steps: usize) {
        if let Some(executor) = self.executor.as_mut() {
            let data = executor.step(steps);
            self.to_ui
                .send(ui::Command::ChildStateUpdate(data))
                .await
                .unwrap();
        }
    }

    fn cmd_breakpoint(&mut self, addr: AddressType) {
        // ptrace::read(self.pid, addr);
        todo!();
    }
}

struct Executor {
    pid: nix::unistd::Pid,

    symbols: Option<()>,
}

pub const ASSEMBLY_ADJECENT_INSTRUCTIONS: usize = 5;

impl Executor {
    fn new(pid: nix::unistd::Pid) -> Self {
        Self { pid, symbols: None }
    }

    fn initialise_symbol_table(&mut self) {
        todo!();
    }

    fn step(&mut self, steps: usize) -> DataPackage {
        assert!(steps > 0);

        let mut data_package = None;

        for _ in 0..steps {
            debug(&self.pid);
            ptrace::step(self.pid, None).unwrap();
            let status = nix::sys::wait::waitpid(self.pid, None).unwrap();
            debug(format!("{:?}", status));
            let data = self.create_data_package();
            data_package = Some(data);
        }

        data_package.unwrap()
    }

    fn create_data_package(&mut self) -> DataPackage {
        let regs = ptrace::getregs(self.pid).unwrap();
        let assembly = self.disassemble(regs.rip);
        DataPackage { regs, assembly }
    }

    fn disassemble(&self, ip: u64) -> Vec<Instruction> {
        const MAX_INSTRUCTION_SIZE: usize = 15;

        let before_len = ASSEMBLY_ADJECENT_INSTRUCTIONS * MAX_INSTRUCTION_SIZE;
        let start = ip.saturating_sub(before_len as u64);
        let total_len =
            (ip - start) as usize + ASSEMBLY_ADJECENT_INSTRUCTIONS * MAX_INSTRUCTION_SIZE;
        let Some(code) = read_process_memory(self.pid, start, total_len) else {
            return Vec::new();
        };
        let current_offset = (ip - start) as usize;

        // Find a decoding that lands exactly on RIP, then keep its five
        // preceding instructions. x86 instructions are variable length, so
        // starting at an arbitrary byte before RIP would misalign the stream.
        let mut previous = Vec::new();
        for offset in 0..current_offset {
            let mut decoder = Decoder::with_ip(
                64,
                &code[offset..current_offset],
                start + offset as u64,
                DecoderOptions::NONE,
            );
            let mut decoded = Vec::new();
            while decoder.can_decode() {
                let instruction = decoder.decode();
                if instruction.is_invalid() {
                    break;
                }
                decoded.push(instruction);
            }
            if decoder.ip() == ip && decoded.len() >= ASSEMBLY_ADJECENT_INSTRUCTIONS {
                previous = decoded
                    .into_iter()
                    .rev()
                    .take(ASSEMBLY_ADJECENT_INSTRUCTIONS)
                    .collect();
                previous.reverse();
            }
        }

        let mut decoder = Decoder::with_ip(64, &code[current_offset..], ip, DecoderOptions::NONE);
        let mut instructions = previous;
        for _ in 0..=ASSEMBLY_ADJECENT_INSTRUCTIONS {
            if !decoder.can_decode() {
                break;
            }
            let instruction = decoder.decode();
            if instruction.is_invalid() {
                break;
            }
            instructions.push(instruction);
        }

        instructions
        // format_instructions(&instructions)
    }
}

pub struct DataPackage {
    pub regs: nix::libc::user_regs_struct,
    pub assembly: Vec<Instruction>,
}

fn read_process_memory(pid: nix::unistd::Pid, address: u64, length: usize) -> Option<Vec<u8>> {
    let word_size = std::mem::size_of::<nix::libc::c_long>();
    let aligned = address & !((word_size as u64) - 1);
    let offset = (address - aligned) as usize;
    let words = (offset + length).div_ceil(word_size);
    let mut bytes = Vec::with_capacity(words * word_size);
    for index in 0..words {
        let word_address = aligned + (index * word_size) as u64;
        let word = ptrace::read(pid, word_address as AddressType).ok()? as nix::libc::c_ulong;
        bytes.extend_from_slice(&word.to_ne_bytes());
    }
    Some(bytes[offset..offset + length].to_vec())
}

// fn format_instructions(instructions: &[Instruction]) -> Vec<String> {
//     let mut formatter = IntelFormatter::new();
//     instructions.iter().map(|instruction| {
//         let mut text = String::new();
//         formatter.format(instruction, &mut text);
//         format!("{:#018x}: {text}", instruction.ip())
//     }).collect()
// }

// let word = ptrace::read(_, _, _) // Get a byte
// let previous = word;
// ptrace::write(_, _, 0xCC); // set a breakpoint
//
// when breakpoint is hit:
//   ptrace::write(_, _, previous) // restore it
//   // wait for user interaction
