//! Halfwords assembled for Cortex-M7 with Clang in unified Thumb syntax.

use keel_thumb_interp::{Cpu, Fault};

const BASE: u32 = 0x2000_0000;

fn encode(words: &[u16]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

fn run(words: &[u16], ram: &mut [u8]) -> Cpu {
    let mut cpu = Cpu::new(1).unwrap();
    cpu.set_sp(BASE).unwrap();
    let code = encode(words);
    cpu.run_with_ram(0, &code, BASE, ram, words.len() as u64)
        .unwrap();
    cpu
}

#[test]
fn pair_order_is_independent_of_register_number_and_of_index_direction() {
    let mut ram = [0; 16];
    let cpu = run(
        &[
            0xa800, 0x2180, 0x2281, // r0=sp, r1=128, r2=129
            0xe9e0, 0x2101, // strd r2, r1, [r0,#4]!
            0xe8f0, 0x9802, // ldrd r9, r8, [r0], #8
            0xf910, 0x3c08, // ldrsb r3, [r0,#-8]
            0xf830, 0x4d04, // ldrh r4, [r0,#-4]!
            0x2502, // movs r5, #2
            0xf93d, 0x6015, // ldrsh.w r6, [sp,r5,lsl #1]
            0xf820, 0x1015, // strh.w r1, [r0,r5,lsl #1]
            0xf99d, 0x500c, // ldrsb.w r5, [sp,#12]
            0xe860, 0x1202, // strd r1, r2, [r0], #-8
            0xbe00,
        ],
        &mut ram,
    );
    assert_eq!(
        &cpu.registers()[..7],
        &[BASE, 128, 129, (-127i32) as u32, 128, (-128i32) as u32, 129]
    );
    assert_eq!(&cpu.registers()[8..10], &[128, 129]);
    assert_eq!(ram, [0, 0, 0, 0, 129, 0, 0, 0, 128, 0, 0, 0, 129, 0, 0, 0]);
}

#[test]
fn literal_loads_align_the_pc_before_applying_the_signed_offset() {
    let cpu = run(
        &[
            0xbf00, 0xe9df, 0x1201, // ldrd r1,r2,[pc,#4] at address 2
            0xe003, // b 16
            0x3210, 0x7654, 0xba98, 0xfedc, 0xf85f, 0x8008, // ldr.w r8,[pc,#-8]
            0xbe00,
        ],
        &mut [],
    );
    assert_eq!(&cpu.registers()[1..3], &[0x7654_3210, 0xfedc_ba98]);
    assert_eq!(cpu.registers()[8], 0xfedc_ba98);
}

#[test]
fn multiple_transfers_capture_the_original_base_before_writeback() {
    let mut ram = [0; 24];
    let cpu = run(
        &[
            0xa800, 0x21c3, 0xaa00, // r0=r2=sp, r1=195
            0xc007, // stm r0!, {r0,r1,r2}
            0x4605, // mov r5,r0
            0x2100, // clear r1
            0xca07, // ldm r2, {r0,r1,r2}
            0x300c, // adds r0,#12
            0xe8a0, 0x0106, // stm.w r0!, {r1,r2,r8}
            0xe930, 0x0218, // ldmdb r0!, {r3,r4,r9}
            0xbe00,
        ],
        &mut ram,
    );
    assert_eq!(&cpu.registers()[..5], &[BASE + 12, 195, BASE, 195, BASE]);
    assert_eq!(&ram[..4], &BASE.to_le_bytes());
    assert_eq!(cpu.registers()[5], BASE + 12);
    assert_eq!(cpu.registers()[9], 0);
}

#[test]
fn exclusive_stores_consume_the_exact_address_and_width_reservation_once() {
    let mut ram = [0xaa; 8];
    let cpu = run(
        &[
            0xa800, 0x2180, 0xe850, 0x2f01, // ldrex r2, [r0,#4]
            0xe840, 0x1301, // strex r3, r1, [r0,#4]
            0xe840, 0x1401, // strex r4, r1, [r0,#4]
            0xe8d0, 0x5f4f, // ldrexb r5, [r0]
            0xe8c0, 0x1f46, // strexb r6, r1, [r0]
            0xe8d0, 0x7f5f, // ldrexh r7, [r0]
            0xf3bf, 0x8f2f, // clrex
            0xe8c0, 0x1f58, // strexh r8, r1, [r0]
            0xbe00,
        ],
        &mut ram,
    );
    assert_eq!(
        &cpu.registers()[2..9],
        &[0xaaaa_aaaa, 0, 1, 0xaa, 0, 0xaa80, 1]
    );
    assert_eq!(ram, [0x80, 0xaa, 0xaa, 0xaa, 0x80, 0, 0, 0]);
    for store in [[0xe840, 0x1301], [0xe8c0, 0x1f43]] {
        let old = ram;
        let cpu = run(
            &[0xa800, 0xe850, 0x2f00, store[0], store[1], 0xbe00],
            &mut ram,
        );
        assert_eq!(cpu.registers()[3], 1);
        assert_eq!(ram, old);
    }
}

#[test]
fn partial_or_misaligned_writes_do_not_update_ram_or_the_base() {
    let mut ram = [0xaa; 10];
    let mut cpu = Cpu::new(1).unwrap();
    cpu.set_sp(BASE).unwrap();
    cpu.step(&encode(&[0xa800])).unwrap(); // r0=sp
    for (words, addr) in [
        ([0xe9e0, 0x2101], BASE + 4), // strd r2,r1,[r0,#4]!
        ([0xe8a0, 0x0106], BASE),     // stm.w r0!, {r1,r2,r8}
    ] {
        let original = cpu.clone();
        assert_eq!(
            cpu.run_with_ram(2, &encode(&words), BASE, &mut ram, 1),
            Err(Fault::Write(addr))
        );
        assert_eq!(cpu, original);
        assert_eq!(ram, [0xaa; 10]);
    }
    cpu.step(&encode(&[0x3001])).unwrap(); // adds r0,#1
    for (words, expected) in [
        ([0xe860, 0x1202], Fault::Write(BASE + 1)),
        ([0xe850, 0x2f01], Fault::Read(BASE + 5)),
        ([0xe8d0, 0x7f5f], Fault::Read(BASE + 1)),
    ] {
        let original = cpu.clone();
        assert_eq!(
            cpu.run_with_ram(4, &encode(&words), BASE, &mut ram, 1),
            Err(expected)
        );
        assert_eq!(cpu, original);
        assert_eq!(ram, [0xaa; 10]);
    }
}

#[test]
fn loads_into_pc_require_a_valid_thumb_address_and_the_last_it_slot() {
    let mut ram = [0; 12];
    for words in [[0xe8bd, 0x8018], [0xf850, 0xfb04]] {
        let mut cpu = Cpu::new(1).unwrap();
        cpu.set_sp(BASE).unwrap();
        cpu.step(&encode(&[0xa800])).unwrap();
        let original = cpu.clone();
        assert_eq!(
            cpu.run_with_ram(2, &encode(&words), BASE, &mut ram, 1),
            Err(Fault::InvalidTarget(0))
        );
        assert_eq!(cpu, original);
        cpu.step(&encode(&[0xbf04])).unwrap(); // itt eq
        let original = cpu.clone();
        assert_eq!(cpu.step(&encode(&words)), Err(Fault::InvalidIt(4)));
        assert_eq!(cpu, original);
    }
    ram[0] = 9;
    let cpu = run(&[0xa800, 0xf850, 0xfb04, 0xbe01, 0xbe02], &mut ram);
    assert_eq!(cpu.pc(), 8);
    assert_eq!(cpu.registers()[0], BASE + 4);
}

#[test]
fn unprivileged_transfers_have_no_writeback_and_route_to_the_unprivileged_bus() {
    struct Protected([u8; 8]);

    impl keel_thumb_interp::Bus for Protected {
        fn read(&mut self, addr: u32, _: &mut [u8]) -> Result<(), Fault> {
            Err(Fault::Read(addr))
        }
        fn write(&mut self, addr: u32, _: &[u8]) -> Result<(), Fault> {
            Err(Fault::Write(addr))
        }
        fn read_unprivileged(&mut self, addr: u32, data: &mut [u8]) -> Result<(), Fault> {
            let start = addr as usize;
            data.copy_from_slice(
                self.0
                    .get(start..start + data.len())
                    .ok_or(Fault::Read(addr))?,
            );
            Ok(())
        }
        fn write_unprivileged(&mut self, addr: u32, data: &[u8]) -> Result<(), Fault> {
            let start = addr as usize;
            self.0
                .get_mut(start..start + data.len())
                .ok_or(Fault::Write(addr))?
                .copy_from_slice(data);
            Ok(())
        }
    }

    let mut cpu = Cpu::new(1).unwrap();
    let mut bus = Protected([0; 8]);
    cpu.step(&encode(&[0x2180])).unwrap(); // movs r1, #128
    for (first, second) in [
        (0xf840, 0x1e00), // strt r1, [r0]
        (0xf820, 0x1e04), // strht r1, [r0,#4]
        (0xf800, 0x1e05), // strbt r1, [r0,#5]
    ] {
        assert_eq!(
            cpu.step_with_bus(&encode(&[first, second]), &mut bus),
            Ok(None)
        );
    }
    assert_eq!(bus.0, [128, 0, 0, 0, 128, 128, 0, 0]);
    for (first, second, expected) in [
        (0xf850, 0x2e00, 128),         // ldrt r2, [r0]
        (0xf810, 0x2e04, 128),         // ldrbt r2, [r0,#4]
        (0xf830, 0x2e04, 0x8080),      // ldrht r2, [r0,#4]
        (0xf910, 0x2e04, 0xffff_ff80), // ldrsbt r2, [r0,#4]
        (0xf930, 0x2e04, 0xffff_8080), // ldrsht r2, [r0,#4]
    ] {
        assert_eq!(
            cpu.step_with_bus(&encode(&[first, second]), &mut bus),
            Ok(None)
        );
        assert_eq!(cpu.registers()[2], expected);
        assert_eq!(cpu.registers()[0], 0);
    }
    assert_eq!(
        cpu.step_with_bus(&encode(&[0x6802]), &mut bus),
        Err(Fault::Read(0))
    );
    cpu.step(&encode(&[0x2301])).unwrap(); // movs r3, #1
    cpu.step(&encode(&[0xf383, 0x8814])).unwrap(); // msr control, r3
    assert_eq!(cpu.step_with_bus(&encode(&[0x6802]), &mut bus), Ok(None));
    assert_eq!(cpu.registers()[2], 128);
}

#[test]
fn preload_hints_on_unmapped_addresses_retire_without_touching_memory() {
    let mut cpu = Cpu::new(1).unwrap();
    for words in [
        [0xf890, 0xf01c], // pld [r0,#28]
        [0xf910, 0xfc1c], // pli [r0,#-28]
        [0xf810, 0xf021], // pld [r0,r1,lsl #2]
        [0xf99f, 0xf01c], // pli [pc,#28]
    ] {
        let pc = cpu.pc();
        let flags = cpu.flags();
        assert_eq!(cpu.step(&encode(&words)), Ok(None));
        assert_eq!(cpu.pc(), pc + 4);
        assert_eq!(cpu.flags(), flags);
    }
}

#[test]
fn a_faulting_strex_consumes_the_reservation_without_writing_its_status() {
    struct WriteFault;

    impl keel_thumb_interp::Bus for WriteFault {
        fn read(&mut self, _: u32, data: &mut [u8]) -> Result<(), Fault> {
            data.fill(0);
            Ok(())
        }
        fn write(&mut self, addr: u32, _: &[u8]) -> Result<(), Fault> {
            Err(Fault::Write(addr))
        }
    }

    let mut cpu = Cpu::new(1).unwrap();
    cpu.step(&encode(&[0x230a])).unwrap();
    cpu.step_with_bus(&encode(&[0xe850, 0x2f00]), &mut WriteFault)
        .unwrap();
    let strex = encode(&[0xe840, 0x1300]);
    let pc = cpu.pc();
    assert_eq!(
        cpu.step_with_bus(&strex, &mut WriteFault),
        Err(Fault::Write(0))
    );
    assert_eq!(cpu.registers()[3], 10);
    assert_eq!(cpu.pc(), pc);
    assert_eq!(cpu.step_with_bus(&strex, &mut WriteFault), Ok(None));
    assert_eq!(cpu.registers()[3], 1);
}
