//! Freestanding Thumb C, Arm ELF32 linking and bounded execution.
use super::Options;
use crate::input::Source;
use keel_link::thumb::RAM_BASE;
use keel_thumb_interp::Cpu;
use object::read::elf::{ElfFile32, ProgramHeader};
use object::{LittleEndian as Le, elf};
use std::io::Write;
use std::path::Path;

pub(super) fn validate_options(
    opts: &Options,
    supplied: &[&str],
    assembly_only: bool,
) -> Result<(), String> {
    if !opts.more_inputs.is_empty() {
        return Err("compile each Thumb translation unit separately".into());
    }
    if assembly_only && (opts.emit_ir || opts.emit_object || opts.preprocess_only) {
        return Err("Thumb -S conflicts with another output mode".into());
    }
    for &flag in supplied {
        match flag {
            "--target" | "-o" | "-I" | "-isystem" | "-D" | "-U" | "-std" | "-ffreestanding"
            | "-fno-builtin" | "-E" | "-dM" | "-S" | "-c" | "--emit-object" | "--emit-ir"
            | "-mfloat-abi=soft" | "-mfloat-abi=hard" | "-nostdinc" => (),
            "-O" if opts.optimization_level == Some(super::optimization::Level::O0) => (),
            _ => return Err(format!("unsupported Thumb C option `{flag}`")),
        }
    }
    Ok(())
}

pub(super) fn compile_c(opts: &Options, input: &str) -> Result<(), String> {
    let module = super::c_module(opts, input, None)?;
    if opts.emit_ir {
        return super::write_output(opts, &module.to_string());
    }
    let assembly = keel_codegen::thumb::compile_with_abi(
        &module,
        opts.thumb_float_abi
            .unwrap_or(keel_codegen::thumb::FloatAbi::Soft),
    )
    .map_err(|e| format!("{input}: {e}"))?;
    if !opts.emit_object {
        return super::write_output(opts, &assembly);
    }
    let output = opts
        .output
        .as_deref()
        .ok_or("Thumb object output requires -o")?;
    let object = keel_asm::thumb::assemble(&assembly).map_err(|e| format!("{input}: {e}"))?;
    super::write_artifact(opts, output, &object)
}

pub(super) fn link(args: &[String]) -> Result<(), String> {
    let mut entry = None;
    let mut output = None;
    let mut inputs = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--" => {
                inputs.extend(args);
                break;
            }
            "-o" if output.is_none() => output = Some(args.next().ok_or("-o requires a path")?),
            "-e" | "--entry" if entry.is_none() => {
                entry = Some(args.next().ok_or("-e requires a Thumb function")?);
            }
            flag if flag.starts_with('-') => {
                return Err(format!(
                    "unsupported or repeated Thumb link option `{flag}`"
                ));
            }
            path => inputs.push(path),
        }
    }
    if inputs.is_empty() {
        return Err("Thumb linking requires at least one object".into());
    }
    let files = inputs
        .iter()
        .map(|path| Source::open(path).map_err(|e| format!("{path}: {e}")))
        .collect::<Result<Vec<_>, _>>()?;
    let objects: Vec<_> = files.iter().map(Source::bytes).collect();
    let image = keel_link::thumb::link(&objects, entry.unwrap_or("_start"), 0x0800_0000)?;
    drop(files);
    let output = Path::new(output.unwrap_or("a.out"));
    keel_util::fs::replace(output, true, |file| file.write_all(&image))
        .map_err(|e| format!("{}: {e}", output.display()))
}

// Keep at least 8 KiB free for the descending stack at program entry.
const RAM_SIZE: u32 = 64 * 1024;
const MAX_STATICS: u32 = RAM_SIZE - 8 * 1024;

struct Image<'a> {
    cpu: Cpu,
    base: u32,
    code: &'a [u8],
    ram: Vec<u8>,
}

// Load by segment so the code addresses remain independent of the section and symbol tables.
fn load(bytes: &[u8]) -> Result<Image<'_>, String> {
    let file = ElfFile32::<Le>::parse(bytes).map_err(|e| e.to_string())?;
    let header = file.elf_header();
    if header.e_type.get(Le) != elf::ET_EXEC
        || header.e_machine.get(Le) != elf::EM_ARM
        || header.e_flags.get(Le) & elf::EF_ARM_EABIMASK != elf::EF_ARM_EABI_VER5
        || header.e_flags.get(Le) & elf::EF_ARM_BE8 != 0
    {
        return Err("expected a little-endian Arm EABI5 executable".into());
    }
    let [segment, rest @ ..] = file.elf_program_headers() else {
        return Err("missing Thumb load segment".into());
    };
    let base = segment.p_vaddr(Le);
    let size = segment.p_filesz(Le);
    let align = segment.p_align(Le);
    if segment.p_type(Le) != elf::PT_LOAD
        || segment.p_flags(Le) != (elf::PF_R | elf::PF_X)
        || segment.p_memsz(Le) != size
        || !base.is_multiple_of(2)
        || (align > 1 && (!align.is_power_of_two() || base % align != segment.p_offset(Le) % align))
        || u64::from(base) + u64::from(size) > 1 << 32
        || (base < RAM_BASE + RAM_SIZE && base.saturating_add(size) > RAM_BASE)
    {
        return Err("expected one file-backed, read-execute Thumb segment".into());
    }
    let code = segment
        .data(Le, bytes)
        .map_err(|_| "truncated Thumb segment")?;
    let mut cpu = Cpu::new(header.e_entry.get(Le)).map_err(|e| e.to_string())?;
    if cpu
        .pc()
        .checked_sub(base)
        .is_none_or(|offset| offset >= size)
    {
        return Err("Thumb entry is outside the load segment".into());
    }
    let mut ram = vec![0; RAM_SIZE as usize];
    match rest {
        [] => (),
        [data] => {
            let align = data.p_align(Le);
            if data.p_type(Le) != elf::PT_LOAD
                || data.p_flags(Le) != (elf::PF_R | elf::PF_W)
                || data.p_vaddr(Le) != RAM_BASE
                || data.p_memsz(Le) > MAX_STATICS
                || data.p_filesz(Le) > data.p_memsz(Le)
                || (align > 1
                    && (!align.is_power_of_two() || RAM_BASE % align != data.p_offset(Le) % align))
            {
                return Err(
                    "expected a read-write Thumb segment within the static RAM budget".into(),
                );
            }
            let initial = data
                .data(Le, bytes)
                .map_err(|_| "truncated Thumb RAM segment")?;
            ram[..initial.len()].copy_from_slice(initial);
        }
        _ => return Err("unexpected extra Thumb segments".into()),
    }
    cpu.set_sp(RAM_BASE + RAM_SIZE).map_err(|e| e.to_string())?;
    Ok(Image {
        cpu,
        base,
        code,
        ram,
    })
}

pub(super) fn emulate(args: &[String]) -> Result<(), String> {
    let mut path = None;
    let mut limit = None;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--max-steps" if limit.is_none() => {
                limit = Some(
                    args.next()
                        .and_then(|value| value.parse::<u64>().ok())
                        .filter(|&n| n != 0)
                        .ok_or("--max-steps requires a positive integer")?,
                );
            }
            name if !name.starts_with('-') && path.is_none() => path = Some(name),
            _ => return Err(format!("unexpected emulate argument `{arg}`")),
        }
    }
    let path = path.ok_or("usage: keel emulate [--max-steps N] <thumb.elf>")?;
    let source = Source::open(path).map_err(|e| format!("{path}: {e}"))?;
    let Image {
        mut cpu,
        base,
        code,
        mut ram,
    } = load(source.bytes()).map_err(|e| format!("{path}: {e}"))?;
    let halt = cpu
        .run_with_ram(base, code, RAM_BASE, &mut ram, limit.unwrap_or(100_000))
        .map_err(|e| format!("{path}: {e}"))?;
    println!(
        "bkpt #{} at {:#010x} after {} steps",
        halt.imm,
        cpu.pc(),
        halt.steps
    );
    let r = cpu.registers();
    for (i, value) in r[..13].iter().enumerate() {
        print!("r{i}={value:#010x} ");
    }
    println!(
        "sp={:#010x} lr={:#010x} pc={:#010x}",
        r[13],
        r[14],
        cpu.pc()
    );
    let f = cpu.flags();
    println!("NZCV={}{}{}{}", f.n as u8, f.z as u8, f.c as u8, f.v as u8);
    Ok(())
}
