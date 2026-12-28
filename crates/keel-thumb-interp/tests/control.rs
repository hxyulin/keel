//! Branch targets, event state, and MSP exception frames (PM0253 §2.4).
use keel_thumb_interp::{Bus, Cpu, Fault};

struct Ram<const N: usize>([u8; N]);

impl<const N: usize> Bus for Ram<N> {
    fn read(&mut self, addr: u32, data: &mut [u8]) -> Result<(), Fault> {
        let start = addr as usize;
        let from = self
            .0
            .get(start..start + data.len())
            .ok_or(Fault::Read(addr))?;
        data.copy_from_slice(from);
        Ok(())
    }
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), Fault> {
        let start = addr as usize;
        let to = self
            .0
            .get_mut(start..start + data.len())
            .ok_or(Fault::Write(addr))?;
        to.copy_from_slice(data);
        Ok(())
    }
}

fn step(cpu: &mut Cpu, op: u16) {
    assert_eq!(cpu.step(&op.to_le_bytes()), Ok(None));
}

#[test]
fn compare_branches_preserve_flags_and_blx_reads_the_target_before_updating_lr() {
    let mut cpu = Cpu::new(1).unwrap();
    step(&mut cpu, 0x200b); // movs r0,#11
    step(&mut cpu, 0x4686); // mov lr,r0
    step(&mut cpu, 0x47f0); // blx lr
    assert_eq!(cpu.pc(), 10);
    assert_eq!(cpu.registers()[14], 7);
    let flags = cpu.flags();
    step(&mut cpu, 0xb100); // cbz r0
    assert!(!cpu.fp_context_active());
    assert_eq!(cpu.pc(), 12);
    step(&mut cpu, 0xb9a0); // cbnz r0,+40
    assert_eq!(cpu.pc(), 56);
    step(&mut cpu, 0x4770);
    assert_eq!(cpu.pc(), 6);
    assert_eq!(cpu.flags(), flags);
    let before = cpu.clone();
    assert_eq!(
        cpu.step(&0x4788u16.to_le_bytes()),
        Err(Fault::InvalidTarget(0))
    );
    assert_eq!(cpu, before);
}

#[test]
fn table_branches_scale_unsigned_entries_and_index_halfwords_in_bytes() {
    let mut cpu = Cpu::new(1).unwrap();
    step(&mut cpu, 0x2001);
    cpu.step(&[0xdf, 0xe8, 0x00, 0xf0, 0, 0xf0]).unwrap(); // tbb [pc,r0]
    assert_eq!(cpu.pc(), 6 + 2 * 0xf0);
    let pc = cpu.pc();
    cpu.step(&[0xdf, 0xe8, 0x10, 0xf0, 0, 0, 2, 0x80]).unwrap();
    assert_eq!(cpu.pc(), pc + 4 + 2 * 0x8002);
}

#[test]
fn events_coalesce_and_a_wakeup_does_not_replay_the_wait() {
    let mut cpu = Cpu::new(1).unwrap();
    for op in [0xbf40, 0xbf40, 0xbf20, 0xbf20] {
        step(&mut cpu, op);
    }
    assert_eq!(cpu.step(&[0, 0xde]), Err(Fault::Sleeping(8)));
    cpu.signal_event();
    step(&mut cpu, 0xbf20);
    assert!(cpu.sleeping());
    cpu.signal_event();
    assert_eq!(cpu.step(&[0xfe, 0xde]), Err(Fault::Undefined(10)));
    assert_eq!(cpu.pc(), 10);
}

#[test]
fn primask_blocks_entry_and_an_irq_restores_the_it_slot_and_stack_alignment() {
    let mut cpu = Cpu::new(0x101).unwrap();
    let mut ram = Ram([0; 128]);
    cpu.set_sp(124).unwrap();
    cpu.step(&[0xef, 0xf3, 0x10, 0x81]).unwrap(); // mrs r1,primask
    step(&mut cpu, 0xb672);
    assert!(cpu.interrupts_masked());
    assert!(!cpu.enter_irq(28, 0x201, &mut ram).unwrap());
    assert_eq!(ram.0, [0; 128]);
    cpu.step(&[0x81, 0xf3, 0x10, 0x88]).unwrap(); // msr primask,r1
    step(&mut cpu, 0x2000);
    step(&mut cpu, 0xbf1a); // itte ne
    let before = *cpu.registers();
    assert!(cpu.enter_irq(28, 0x201, &mut ram).unwrap());
    assert_eq!(cpu.active_irq(), Some(28));
    assert_eq!(cpu.registers()[13], 88);
    assert_eq!(cpu.registers()[14], 0xffff_fff9);
    assert_eq!(cpu.pc(), 0x200);
    assert_eq!(&ram.0[112..116], &before[15].to_le_bytes());
    assert_eq!(&ram.0[116..120], &0x4500_1a00u32.to_le_bytes());
    assert!(!cpu.enter_irq(2, 0x301, &mut ram).unwrap());
    step(&mut cpu, 0x20ff);
    assert_eq!(cpu.registers()[0], 255);
    cpu.step_with_bus(&[0x70, 0x47], &mut ram).unwrap();
    assert_eq!(cpu.active_irq(), None);
    assert_eq!(cpu.registers(), &before);
    assert!(cpu.flags().z);
    for op in [0x2101, 0x2202, 0x2303, 0xbf20] {
        step(&mut cpu, op);
    }
    assert_eq!(&cpu.registers()[1..4], &[0, 0, 3]);
    assert!(!cpu.sleeping());
}

#[test]
fn a_bad_vector_or_saved_thumb_state_cannot_partially_restore_a_handler() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 128]);
    cpu.set_sp(128).unwrap();
    let before = cpu.clone();
    assert_eq!(cpu.enter_irq(1, 4, &mut ram), Err(Fault::InvalidTarget(4)));
    assert_eq!(cpu, before);
    assert!(cpu.enter_irq(1, 5, &mut ram).unwrap());
    cpu.step_with_bus(&[0x10, 0xb5], &mut ram).unwrap(); // push {r4,lr}
    step(&mut cpu, 0x2401);
    ram.0[127] = 0;
    let before = cpu.clone();
    assert_eq!(
        cpu.step_with_bus(&[0x10, 0xbd], &mut ram),
        Err(Fault::InvalidFrame(96))
    );
    assert_eq!(cpu, before);
    ram.0[127] = 1;
    cpu.step_with_bus(&[0x10, 0xbd], &mut ram).unwrap();
    assert_eq!(cpu.registers()[4], 0);
    assert_eq!(cpu.registers()[13], 128);
    assert_eq!(cpu.pc(), 0);
}

#[test]
fn explicit_flag_writes_survive_it_and_barriers_preserve_apsr() {
    let mut cpu = Cpu::new(1).unwrap();
    cpu.step(&[0xc8, 0xf6, 0, 0x00]).unwrap(); // movt r0,#0x8800
    step(&mut cpu, 0xbf18); // it ne
    cpu.step(&[0x80, 0xf3, 0x00, 0x88]).unwrap(); // msr apsr_nzcvq,r0
    for barrier in [0x4f, 0x5f, 0x6f] {
        cpu.step(&[0xbf, 0xf3, barrier, 0x8f]).unwrap();
    }
    cpu.step(&[0xef, 0xf3, 0x00, 0x81]).unwrap();
    assert_eq!(cpu.registers()[1], 0x8800_0000);
}

#[test]
fn nested_handlers_restore_the_interrupted_irq_it_state_and_aligned_stack() {
    let mut cpu = Cpu::new(0x101).unwrap();
    let mut ram = Ram([0; 128]);
    cpu.set_sp(128).unwrap();
    let thread = *cpu.registers();
    assert!(cpu.preempt_irq(159, 0x201, &mut ram).unwrap());
    cpu.step_with_bus(&[0x10, 0xb4], &mut ram).unwrap(); // push {r4}
    step(&mut cpu, 0x2000); // movs r0,#0
    step(&mut cpu, 0xbf1a); // itte ne
    let outer = *cpu.registers();
    assert!(cpu.preempt_irq(53, 0x301, &mut ram).unwrap());
    assert_eq!(cpu.registers()[13], 56);
    assert_eq!(cpu.registers()[14], 0xffff_fff1);
    assert_eq!(&ram.0[76..80], &0xffff_fff9u32.to_le_bytes());
    // Z, ITTE NE, Thumb, alignment pad and exception 175 (IRQ 159).
    assert_eq!(&ram.0[84..88], &0x4500_1aafu32.to_le_bytes());
    step(&mut cpu, 0x2007);
    assert_eq!(cpu.registers()[0], 7);
    let middle = *cpu.registers();
    assert!(cpu.preempt_irq(28, 0x401, &mut ram).unwrap());
    assert_eq!(cpu.active_irq(), Some(28));
    assert_eq!(&ram.0[44..48], &0xffff_fff1u32.to_le_bytes());
    assert_eq!(&ram.0[52..56], &0x0100_0045u32.to_le_bytes());
    for irq in [28, 53, 159] {
        assert!(cpu.irq_active(irq));
        assert!(!cpu.preempt_irq(irq, 0x501, &mut ram).unwrap());
    }

    step(&mut cpu, 0x2000);
    cpu.step_with_bus(&[0x70, 0x47], &mut ram).unwrap(); // bx lr
    assert!(!cpu.irq_active(28));
    assert_eq!(cpu.active_irq(), Some(53));
    assert_eq!(cpu.registers(), &middle);
    assert!(!cpu.flags().z);
    cpu.step_with_bus(&[0x70, 0x47], &mut ram).unwrap();
    assert_eq!(cpu.active_irq(), Some(159));
    assert_eq!(cpu.registers(), &outer);
    assert!(cpu.flags().z);
    for op in [0x2101, 0x2202, 0x2303] {
        step(&mut cpu, op);
    }
    assert_eq!(&cpu.registers()[1..4], &[0, 0, 3]);
    cpu.step_with_bus(&[0x10, 0xbc], &mut ram).unwrap(); // pop {r4}
    cpu.step_with_bus(&[0x70, 0x47], &mut ram).unwrap();
    assert_eq!(cpu.active_irq(), None);
    assert_eq!(cpu.registers(), &thread);
}

#[test]
fn a_nested_pop_cannot_skip_the_parent_or_resume_a_forged_irq() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 128]);
    cpu.set_sp(128).unwrap();
    assert!(cpu.enter_irq(239, 5, &mut ram).unwrap());
    assert!(cpu.preempt_irq(0, 9, &mut ram).unwrap());
    cpu.step_with_bus(&[0x10, 0xb5], &mut ram).unwrap(); // push {r4,lr}
    step(&mut cpu, 0x2401);
    let before = cpu.clone();
    let pop = [0x10, 0xbd]; // pop {r4,pc}
    ram.0[60..64].copy_from_slice(&0xffff_fff9u32.to_le_bytes());
    assert_eq!(
        cpu.step_with_bus(&pop, &mut ram),
        Err(Fault::InvalidTarget(0xffff_fff9))
    );
    assert_eq!(cpu, before);
    ram.0[60..64].copy_from_slice(&0xffff_fff1u32.to_le_bytes());
    for ipsr in [0, 16, 254] {
        ram.0[92] = ipsr;
        assert_eq!(
            cpu.step_with_bus(&pop, &mut ram),
            Err(Fault::InvalidFrame(64))
        );
        assert_eq!(cpu, before);
    }
    ram.0[92] = 255;
    cpu.step_with_bus(&pop, &mut ram).unwrap();
    assert_eq!(cpu.registers()[4], 0);
    assert_eq!(cpu.active_irq(), Some(239));
    assert_eq!(cpu.registers()[14], 0xffff_fff9);
}

#[test]
fn masked_and_failed_preemptions_preserve_the_current_handler() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 128]);
    cpu.set_sp(48).unwrap();
    assert!(cpu.enter_irq(0, 5, &mut ram).unwrap());
    let saved = ram.0;
    step(&mut cpu, 0xb672); // cpsid i
    assert!(!cpu.preempt_irq(1, 9, &mut ram).unwrap());
    step(&mut cpu, 0xb662); // cpsie i
    let before = cpu.clone();
    assert_eq!(
        cpu.preempt_irq(240, 9, &mut ram),
        Err(Fault::InvalidIrq(240))
    );
    assert_eq!(
        cpu.preempt_irq(1, 8, &mut ram),
        Err(Fault::InvalidTarget(8))
    );
    assert_eq!(
        cpu.preempt_irq(1, 9, &mut ram),
        Err(Fault::Write(0xffff_fff0))
    );
    assert_eq!(cpu, before);
    assert_eq!(ram.0, saved);
}

#[test]
fn preempting_a_call_restores_its_link_register_and_keeps_primask_live() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 128]);
    cpu.set_sp(128).unwrap();
    assert!(cpu.enter_irq(1, 0x201, &mut ram).unwrap());
    cpu.step_with_bus(&[0x00, 0xb5], &mut ram).unwrap(); // push {lr}
    step(&mut cpu, 0x200b); // movs r0,#11
    step(&mut cpu, 0x4780); // blx r0
    step(&mut cpu, 0xbf20); // wfe consumes the exception entry event
    assert!(!cpu.sleeping());
    step(&mut cpu, 0xbf20); // wfe
    assert!(cpu.sleeping());
    assert!(cpu.preempt_irq(2, 0x301, &mut ram).unwrap());
    assert!(!cpu.sleeping());
    cpu.step(&[0xb7, 0xee, 0x00, 0x1a]).unwrap(); // vmov.f32 s2,#1
    assert!(cpu.fp_context_active());
    step(&mut cpu, 0xb672); // cpsid i
    cpu.step_with_bus(&[0x70, 0x47], &mut ram).unwrap();
    assert!(cpu.interrupts_masked());
    assert_eq!(cpu.active_irq(), Some(1));
    assert!(!cpu.fp_context_active());
    assert_eq!(cpu.pc(), 14);
    assert_eq!(cpu.registers()[14], 0x207);
    step(&mut cpu, 0x4770); // bx lr
    assert_eq!(cpu.pc(), 0x206);
    cpu.step_with_bus(&[0x5d, 0xf8, 0x04, 0xfb], &mut ram)
        .unwrap(); // ldr.w pc,[sp],#4
    assert_eq!(cpu.active_irq(), None);
    assert_eq!(cpu.registers()[13], 128);
    assert!(cpu.interrupts_masked());
    assert_eq!(cpu.pc(), 0);
}

const ONE: [u8; 4] = [0xb7, 0xee, 0x00, 0x0a]; // vmov.f32 s0,#1
const TWO: [u8; 4] = [0xb0, 0xee, 0x00, 0x0a]; // vmov.f32 s0,#2
const READ_S0: [u8; 4] = [0x10, 0xee, 0x10, 0x0a]; // vmov r0,s0
const BX_LR: [u8; 2] = [0x70, 0x47];

#[test]
fn a_higher_irq_can_trigger_the_threads_lazy_save_across_an_integer_handler() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0xa5; 256]);
    cpu.set_sp(252).unwrap();
    cpu.step(&ONE).unwrap();
    cpu.step(&[0xf0, 0xee, 0x00, 0x7a]).unwrap(); // vmov.f32 s15,#2
    cpu.step(&[0xb5, 0xee, 0x40, 0x0a]).unwrap(); // vcmp.f32 s0,#0
    assert!(cpu.enter_irq(1, 0x101, &mut ram).unwrap());
    assert_eq!(&cpu.registers()[13..15], &[144, 0xffff_ffe9]);
    assert!(!cpu.fp_context_active());
    assert_eq!(cpu.lazy_fp_address(), Some(176));
    assert_eq!(&ram.0[176..], &[0xa5; 80]);
    assert!(cpu.preempt_irq(2, 0x201, &mut ram).unwrap());
    assert_eq!(&cpu.registers()[13..15], &[112, 0xffff_fff1]);
    assert_eq!(cpu.lazy_fp_address(), Some(176));
    cpu.step_with_bus(&TWO, &mut ram).unwrap();
    assert!(cpu.fp_context_active());
    assert_eq!(cpu.lazy_fp_address(), None);
    assert_eq!(ram.0[176..180], 1f32.to_le_bytes());
    assert_eq!(ram.0[236..240], 2f32.to_le_bytes());
    assert_eq!(ram.0[240..244], 0x2000_0000u32.to_le_bytes());
    assert_eq!(&ram.0[244..], &[0xa5; 12]); // Reserved word, alignment and original top.
    cpu.step(&[0xb0, 0xee, 0x00, 0x8a]).unwrap(); // vmov.f32 s16,#2
    cpu.step(&[0xb4, 0xee, 0x40, 0x0a]).unwrap(); // vcmp.f32 s0,s0
    cpu.step_with_bus(&BX_LR, &mut ram).unwrap();
    assert_eq!(cpu.active_irq(), Some(1));
    cpu.step_with_bus(&BX_LR, &mut ram).unwrap();
    assert_eq!(cpu.registers()[13], 252);
    assert!(cpu.fp_context_active());
    cpu.step(&READ_S0).unwrap();
    cpu.step(&[0x18, 0xee, 0x10, 0x1a]).unwrap(); // vmov r1,s16
    assert_eq!(&cpu.registers()[..2], &[1f32.to_bits(), 2f32.to_bits()]);
    cpu.step(&[0xf1, 0xee, 0x10, 0xfa]).unwrap(); // vmrs apsr_nzcv,fpscr
    assert!(cpu.flags().c && !cpu.flags().z);
}

#[test]
fn two_extended_frames_restore_their_own_saved_values_from_the_bus() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 256]);
    cpu.set_sp(256).unwrap();
    cpu.step(&ONE).unwrap();
    assert!(cpu.enter_irq(1, 0x101, &mut ram).unwrap());
    cpu.step_with_bus(&TWO, &mut ram).unwrap();
    assert!(cpu.preempt_irq(2, 0x201, &mut ram).unwrap());
    assert_eq!(&cpu.registers()[13..15], &[48, 0xffff_ffe1]);
    cpu.step_with_bus(&ONE, &mut ram).unwrap();
    assert_eq!(ram.0[80..84], 2f32.to_le_bytes());
    ram.0[80..84].copy_from_slice(&(-3f32).to_le_bytes());
    cpu.step_with_bus(&BX_LR, &mut ram).unwrap();
    cpu.step(&READ_S0).unwrap();
    assert_eq!(cpu.registers()[0], (-3f32).to_bits());
    assert_eq!(&cpu.registers()[13..15], &[152, 0xffff_ffe9]);
    cpu.step_with_bus(&BX_LR, &mut ram).unwrap();
    cpu.step(&READ_S0).unwrap();
    assert_eq!(cpu.registers()[0], 1f32.to_bits());
    assert_eq!(cpu.registers()[13], 256);
}

#[test]
fn a_fault_on_the_lazy_area_does_not_partially_save_or_restore_registers() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut short = Ram([0; 56]);
    cpu.set_sp(128).unwrap();
    cpu.step(&ONE).unwrap();
    assert!(cpu.enter_irq(1, 0x101, &mut short).unwrap());
    step(&mut cpu, 0x2000); // movs r0,#0
    step(&mut cpu, 0xbf18); // it ne
    cpu.step_with_bus(&TWO, &mut short).unwrap(); // Skipped, no save.
    let before = cpu.clone();
    assert_eq!(cpu.step_with_bus(&TWO, &mut short), Err(Fault::Write(56)));
    assert_eq!(cpu, before);
    let mut integer_only = cpu.clone();
    integer_only.step_with_bus(&BX_LR, &mut short).unwrap();
    assert!(integer_only.fp_context_active());
    assert_eq!(integer_only.lazy_fp_address(), None);
    integer_only.step(&READ_S0).unwrap();
    assert_eq!(integer_only.registers()[0], 1f32.to_bits());

    let mut full = Ram([0; 128]);
    full.0[..56].copy_from_slice(&short.0);
    cpu.step_with_bus(&TWO, &mut full).unwrap();
    let before = cpu.clone();
    assert_eq!(cpu.step_with_bus(&BX_LR, &mut short), Err(Fault::Read(56)));
    assert_eq!(cpu, before);
    cpu.step_with_bus(&BX_LR, &mut full).unwrap();
    cpu.step(&READ_S0).unwrap();
    assert_eq!(cpu.registers()[0], 1f32.to_bits());
}

#[test]
fn integer_preemption_preserves_a_lazy_save_and_return_cannot_forge_the_frame_size() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 160]);
    cpu.set_sp(160).unwrap();
    cpu.step(&ONE).unwrap();
    assert!(cpu.enter_irq(1, 0x101, &mut ram).unwrap());
    assert!(cpu.preempt_irq(2, 0x201, &mut ram).unwrap());
    cpu.step_with_bus(&BX_LR, &mut ram).unwrap();
    assert_eq!(cpu.lazy_fp_address(), Some(88));

    cpu.step_with_bus(&[0x00, 0xb5], &mut ram).unwrap(); // push {lr}
    ram.0[52..56].copy_from_slice(&0xffff_fff9u32.to_le_bytes());
    let before = cpu.clone();
    assert_eq!(
        cpu.step_with_bus(&[0x00, 0xbd], &mut ram), // pop {pc}
        Err(Fault::InvalidTarget(0xffff_fff9))
    );
    assert_eq!(cpu, before);
    ram.0[52..56].copy_from_slice(&0xffff_ffe9u32.to_le_bytes());
    cpu.step_with_bus(&[0x00, 0xbd], &mut ram).unwrap();
    assert_eq!(cpu.registers()[13], 160);
    assert!(cpu.fp_context_active());
}

#[test]
fn the_fp_access_check_precedes_even_a_faulting_load_and_can_retry() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 128]);
    cpu.set_sp(128).unwrap();
    cpu.step(&ONE).unwrap();
    assert!(cpu.enter_irq(1, 0x101, &mut ram).unwrap());
    step(&mut cpu, 0x2080); // movs r0,#128
    let load = [0x90, 0xed, 0x00, 0x0a]; // vldr s0,[r0]
    let before = *cpu.registers();
    assert_eq!(cpu.step_with_bus(&load, &mut ram), Err(Fault::Read(128)));
    assert_eq!(cpu.registers(), &before);
    assert!(cpu.fp_context_active());
    assert_eq!(cpu.lazy_fp_address(), None);
    assert_eq!(ram.0[56..60], 1f32.to_le_bytes());

    let mut full = Ram([0; 132]);
    full.0[..128].copy_from_slice(&ram.0);
    full.0[56..60].copy_from_slice(&(-1f32).to_le_bytes());
    cpu.step_with_bus(&load, &mut full).unwrap();
    assert!(cpu.fp_context_active());
    cpu.step_with_bus(&BX_LR, &mut full).unwrap();
    cpu.step(&READ_S0).unwrap();
    assert_eq!(cpu.registers()[0], (-1f32).to_bits());
}

// The expected words come from Arm DDI 0403E.e §§B1.5.6–8 and Figure B1-4.
// clang -target thumbv7em-none-eabihf -mcpu=cortex-m7 -mfpu=fpv5-d16 -mthumb
// assembled the instruction bytes independently of Keel.
#[test]
fn a_lazy_frame_matches_the_armv7_m_stack_layout_and_restores_all_sixteen_words() {
    let mut cpu = Cpu::new(0x1001).unwrap();
    let mut ram = Ram([0xa5; 512]);
    cpu.set_sp(508).unwrap();
    let samples = std::array::from_fn::<_, 16, _>(|i| (1.0f32 + i as f32).to_le_bytes());
    ram.0[..64].copy_from_slice(samples.as_flattened());
    for op in [
        0x2107, // movs r1,#7
        0x2203, // movs r2,#3
        0x2319, // movs r3,#25
        0x468c, // mov r12,r1
        0x4696, // mov lr,r2
    ] {
        step(&mut cpu, op);
    }
    let load = [0x90, 0xec, 0x10, 0x0a]; // vldmia r0,{s0-s15}
    cpu.step_with_bus(&load, &mut ram).unwrap();
    cpu.step(&[0xb5, 0xee, 0x40, 0x0a]).unwrap(); // vcmp.f32 s0,#0
    assert!(cpu.enter_irq(28, 0x2001, &mut ram).unwrap());
    let core = [0u32, 7, 3, 25, 7, 3, 0x1012, 0x0100_0200].map(u32::to_le_bytes);
    assert_eq!(&cpu.registers()[13..15], &[400, 0xffff_ffe9]);
    assert_eq!(&ram.0[400..432], core.as_flattened());
    assert_eq!(&ram.0[432..], &[0xa5; 80]);

    let vmrs = [0xf1, 0xee, 0x10, 0xfa]; // vmrs apsr_nzcv,fpscr
    cpu.step_with_bus(&vmrs, &mut ram).unwrap();
    assert_eq!(&ram.0[432..496], samples.as_flattened());
    assert_eq!(ram.0[496..500], 0x2000_0000u32.to_le_bytes());
    assert_eq!(&ram.0[500..], &[0xa5; 12]);
    // PM0253 §4.7.7 describes a dummy FPSCR read forcing a save and clear.
    assert_eq!(cpu.flags(), keel_thumb_interp::Flags::default());
    step(&mut cpu, 0x2040); // movs r0,#64
    cpu.step_with_bus(&load, &mut ram).unwrap();
    ram.0[..64].fill(0);
    // DSP extension APSR.GE bits in the stacked xPSR survive both return and VMRS.
    ram.0[430] = 0x0a;
    cpu.step_with_bus(&BX_LR, &mut ram).unwrap();
    cpu.step(&vmrs).unwrap();
    cpu.step_with_bus(&[0x80, 0xec, 0x10, 0x0a], &mut ram)
        .unwrap(); // vstmia r0,{s0-s15}
    cpu.step(&[0xef, 0xf3, 0x00, 0x81]).unwrap(); // mrs r1,apsr
    assert_eq!(&ram.0[..64], samples.as_flattened());
    assert_eq!(cpu.registers()[1], 0x200a_0000);
    assert_eq!(cpu.registers()[13], 508);
    assert!(cpu.enter_irq(28, 0x2001, &mut ram).unwrap());
    assert_eq!(ram.0[428..432], 0x210a_0200u32.to_le_bytes());
}

#[test]
fn mrs_ipsr_distinguishes_thread_mode_and_the_largest_external_irq() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 64]);
    cpu.set_sp(64).unwrap();
    let ipsr = [0xef, 0xf3, 0x05, 0x81]; // mrs r1, ipsr
    step(&mut cpu, 0x21ff);
    cpu.step(&ipsr).unwrap();
    assert_eq!(cpu.registers()[1], 0);
    assert!(cpu.enter_irq(239, 0x101, &mut ram).unwrap());
    cpu.step(&ipsr).unwrap();
    assert_eq!(cpu.registers()[1], 255);
    cpu.step_with_bus(&[0x70, 0x47], &mut ram).unwrap();
    assert_eq!(cpu.registers()[1], 0);
}

#[test]
fn nested_system_and_external_handlers_save_the_architectural_exception_number() {
    use keel_thumb_interp::SystemException::{PendSv, SysTick};
    let mut cpu = Cpu::new(0x101).unwrap();
    let mut ram = Ram([0; 128]);
    cpu.set_sp(128).unwrap();
    let thread = *cpu.registers();
    assert!(
        cpu.preempt_system_exception(PendSv, 0x201, &mut ram)
            .unwrap()
    );
    assert_eq!(cpu.ipsr(), 14);
    assert_eq!(cpu.active_irq(), None);
    assert!(!cpu.enter_irq(11, 0x301, &mut ram).unwrap());
    assert!(
        cpu.preempt_system_exception(SysTick, 0x301, &mut ram)
            .unwrap()
    );
    assert_eq!(cpu.registers()[14], 0xffff_fff1);
    assert_eq!(&ram.0[92..96], &0x0100_000eu32.to_le_bytes());
    cpu.step(&[0xef, 0xf3, 0x05, 0x80]).unwrap();
    assert_eq!(cpu.registers()[0], 15);
    assert!(cpu.preempt_irq(11, 0x401, &mut ram).unwrap());
    assert_eq!(&ram.0[60..64], &0x0100_000fu32.to_le_bytes());
    assert_eq!(cpu.ipsr(), 27);
    assert_eq!(cpu.active_irq(), Some(11));
    for source in [SysTick, PendSv] {
        assert!(
            !cpu.preempt_system_exception(source, 0x501, &mut ram)
                .unwrap()
        );
    }
    let before = cpu.clone();
    ram.0[60] = 31;
    assert_eq!(
        cpu.step_with_bus(&[0x70, 0x47], &mut ram),
        Err(Fault::InvalidFrame(32))
    );
    assert_eq!(cpu, before);
    ram.0[60] = 15;
    for number in [15, 14, 0] {
        cpu.step_with_bus(&[0x70, 0x47], &mut ram).unwrap();
        assert_eq!(cpu.ipsr(), number);
    }
    assert_eq!(cpu.registers(), &thread);
}

#[test]
fn masked_or_failed_systick_entry_preserves_the_interrupted_context() {
    use keel_thumb_interp::SystemException::SysTick;
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 32]);
    cpu.set_sp(64).unwrap();
    step(&mut cpu, 0xb672);
    let masked = cpu.clone();
    assert!(
        !cpu.preempt_system_exception(SysTick, 0x101, &mut ram)
            .unwrap()
    );
    assert_eq!(cpu, masked);
    step(&mut cpu, 0xb662);
    let thread = cpu.clone();
    assert_eq!(
        cpu.preempt_system_exception(SysTick, 0x101, &mut ram),
        Err(Fault::Write(32))
    );
    assert_eq!(
        cpu.preempt_system_exception(SysTick, 0x100, &mut ram),
        Err(Fault::InvalidTarget(0x100))
    );
    assert_eq!(cpu, thread);
    assert_eq!(ram.0, [0; 32]);
}

#[test]
fn mov_to_pc_branches_in_thumb_state_without_linking_or_exchanging() {
    for target in [0x1a, 0x1b] {
        let mut cpu = Cpu::new(1).unwrap();
        step(&mut cpu, 0x2500 | target); // movs r5,#target
        let flags = cpu.flags();
        step(&mut cpu, 0x46af); // mov pc,r5
        assert_eq!(cpu.pc(), 0x1a);
        assert_eq!(cpu.flags(), flags);
        assert_eq!(cpu.registers()[14], 0);
        step(&mut cpu, 0xbf08); // it eq (skipped)
        step(&mut cpu, 0x46af);
        assert_eq!(cpu.pc(), 0x1e);
        step(&mut cpu, 0xbf18); // it ne
        step(&mut cpu, 0x46af);
        assert_eq!(cpu.pc(), 0x1a);
    }
}

#[test]
fn mov_to_pc_does_not_treat_lr_as_an_exception_return_token() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 128]);
    cpu.set_sp(128).unwrap();
    assert!(cpu.enter_irq(1, 5, &mut ram).unwrap());
    step(&mut cpu, 0x46f7); // mov pc,lr
    assert_eq!(cpu.pc(), 0xffff_fff8);
    assert_eq!(cpu.active_irq(), Some(1));
    assert_eq!(cpu.registers()[13], 96);
}

fn wide(cpu: &mut Cpu, first: u16, second: u16) {
    let bytes = [first.to_le_bytes(), second.to_le_bytes()];
    assert_eq!(cpu.step(bytes.as_flattened()), Ok(None));
}

fn read_special(cpu: &mut Cpu, sysm: u16) -> u32 {
    wide(cpu, 0xf3ef, 0x8300 | sysm); // mrs r3, ...
    cpu.registers()[3]
}

#[test]
fn basepri_max_raises_the_mask_using_only_the_low_eight_bits() {
    let mut cpu = Cpu::new(1).unwrap();
    for (input, expected) in [(0x190, 0x90), (0x100, 0x90), (0xa0, 0x90), (0x150, 0x50)] {
        wide(&mut cpu, 0xf240, ((input & 0x700) << 4) | (input & 0xff)); // movw r0, #input
        wide(&mut cpu, 0xf380, 0x8812); // msr basepri_max, r0
        assert_eq!(cpu.basepri(), expected);
        assert_eq!(read_special(&mut cpu, 17), u32::from(expected));
        assert_eq!(read_special(&mut cpu, 18), u32::from(expected));
    }
    step(&mut cpu, 0x2000);
    wide(&mut cpu, 0xf380, 0x8811); // msr basepri, r0
    assert_eq!(cpu.basepri(), 0);
    assert_eq!(read_special(&mut cpu, 18), 0);
}

#[test]
fn faultmask_blocks_configurable_exceptions_and_is_cleared_by_return() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 256]);
    cpu.set_sp(256).unwrap();
    step(&mut cpu, 0x2001);
    wide(&mut cpu, 0xf380, 0x8813); // msr faultmask, r0
    assert!(cpu.faultmask());
    assert_eq!(read_special(&mut cpu, 19), 1);
    assert!(!cpu.enter_irq(0, 0x201, &mut ram).unwrap());
    assert!(
        !cpu.preempt_system_exception(keel_thumb_interp::SystemException::SysTick, 0x201, &mut ram)
            .unwrap()
    );
    step(&mut cpu, 0x2000);
    wide(&mut cpu, 0xf380, 0x8813); // ExecutionPriority is already -1.
    assert!(cpu.faultmask());
    step(&mut cpu, 0xb661); // cpsie f
    assert!(!cpu.faultmask());
    assert!(cpu.enter_irq(0, 0x201, &mut ram).unwrap());
    step(&mut cpu, 0xb673); // cpsid if
    assert!(cpu.faultmask());
    assert!(cpu.interrupts_masked());
    cpu.step_with_bus(&0x4770_u16.to_le_bytes(), &mut ram)
        .unwrap();
    assert!(!cpu.faultmask());
    assert!(cpu.interrupts_masked());
}

#[test]
fn status_aliases_read_apsr_and_ipsr_but_hide_execution_state() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 256]);
    cpu.set_sp(256).unwrap();
    step(&mut cpu, 0x2000);
    wide(&mut cpu, 0xf6cf, 0x00ff); // movt r0, #0xf8ff
    wide(&mut cpu, 0xf380, 0x8c03); // msr xpsr_nzcvqg, r0
    let apsr = 0xf80f_0000;
    assert_eq!(read_special(&mut cpu, 0), apsr);
    assert!(cpu.enter_irq(5, 0x201, &mut ram).unwrap());
    wide(&mut cpu, 0xf380, 0x8805); // msr ipsr, r0
    wide(&mut cpu, 0xf380, 0x8806); // msr epsr, r0
    assert_eq!(read_special(&mut cpu, 1), apsr | 21);
    assert_eq!(read_special(&mut cpu, 2), apsr);
    assert_eq!(read_special(&mut cpu, 3), apsr | 21);
    assert_eq!(read_special(&mut cpu, 5), 21);
    assert_eq!(read_special(&mut cpu, 6), 0);
    assert_eq!(read_special(&mut cpu, 7), 21);
    wide(&mut cpu, 0xf384, 0x8400); // msr apsr_g, r4
    assert_eq!(read_special(&mut cpu, 3), 0xf800_0015);
}

#[test]
fn psp_frames_use_msp_in_the_handler_and_restore_the_process_stack_on_return() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 512]);
    cpu.set_sp(512).unwrap();
    wide(&mut cpu, 0xf240, 0x1006); // movw r0, #0x106
    wide(&mut cpu, 0xf380, 0x8809); // msr psp, r0, discards low bits
    assert_eq!(read_special(&mut cpu, 9), 260);
    assert_eq!(read_special(&mut cpu, 8), 512);
    step(&mut cpu, 0x2002);
    wide(&mut cpu, 0xf380, 0x8814); // msr control, r0
    assert_eq!(cpu.control(), 2);
    assert_eq!(cpu.registers()[13], 260);
    let resumed = cpu.pc();
    assert!(cpu.enter_irq(5, 0x201, &mut ram).unwrap());
    assert_eq!(cpu.registers()[13..15], [512, 0xffff_fffd]);
    assert_eq!(read_special(&mut cpu, 9), 224);
    assert_eq!(read_special(&mut cpu, 20), 0);
    wide(&mut cpu, 0xf380, 0x8814); // Handler mode ignores SPSEL writes.
    assert_eq!(cpu.control(), 0);
    assert_eq!(&ram.0[248..252], &resumed.to_le_bytes());
    cpu.step_with_bus(&0x4770_u16.to_le_bytes(), &mut ram)
        .unwrap();
    assert_eq!(cpu.pc(), resumed);
    assert_eq!(cpu.registers()[13], 260);
    assert_eq!(cpu.control(), 2);
    assert_eq!(read_special(&mut cpu, 8), 512);
}

#[test]
fn unprivileged_thread_cannot_change_stack_banks_or_interrupt_masks() {
    let mut cpu = Cpu::new(1).unwrap();
    cpu.set_sp(256).unwrap();
    step(&mut cpu, 0x2080);
    wide(&mut cpu, 0xf380, 0x8811); // msr basepri, r0
    step(&mut cpu, 0x2001);
    wide(&mut cpu, 0xf380, 0x8814); // msr control, r0
    assert_eq!(read_special(&mut cpu, 20), 1);
    step(&mut cpu, 0x2000);
    wide(&mut cpu, 0xf380, 0x8814); // Cannot regain privilege.
    wide(&mut cpu, 0xf380, 0x8808); // msr msp, r0
    wide(&mut cpu, 0xf380, 0x8811); // msr basepri, r0
    step(&mut cpu, 0xb673); // cpsid if
    assert_eq!(read_special(&mut cpu, 8), 0);
    assert_eq!(read_special(&mut cpu, 17), 0);
    assert_eq!(cpu.registers()[13], 256);
    assert_eq!(cpu.control(), 1);
    assert_eq!(cpu.basepri(), 0x80);
    assert!(!cpu.faultmask());
    assert!(!cpu.interrupts_masked());

    wide(&mut cpu, 0xeeb7, 0x0a00); // vmov.f32 s0, #1
    assert_eq!(cpu.control(), 5);
}

#[test]
fn exception_entry_and_return_each_invalidate_the_local_exclusive_reservation() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = Ram([0; 256]);
    cpu.set_sp(256).unwrap();
    step(&mut cpu, 0x2000);
    step(&mut cpu, 0x2108);
    let ldrex = [0x50, 0xe8, 0x00, 0x2f]; // ldrex r2, [r0]
    let strex = [0x40, 0xe8, 0x00, 0x14]; // strex r4, r1, [r0]
    cpu.step_with_bus(&ldrex, &mut ram).unwrap();
    assert!(cpu.enter_irq(7, 0x201, &mut ram).unwrap());
    cpu.step_with_bus(&strex, &mut ram).unwrap();
    assert_eq!(cpu.registers()[4], 1);
    cpu.step_with_bus(&ldrex, &mut ram).unwrap();
    cpu.step_with_bus(&0x4770_u16.to_le_bytes(), &mut ram)
        .unwrap();
    cpu.step_with_bus(&strex, &mut ram).unwrap();
    assert_eq!(cpu.registers()[4], 1);
    assert_eq!(&ram.0[..4], &[0; 4]);
    cpu.step_with_bus(&ldrex, &mut ram).unwrap();
    cpu.step_with_bus(&strex, &mut ram).unwrap();
    assert_eq!(cpu.registers()[4], 0);
    assert_eq!(&ram.0[..4], &[8, 0, 0, 0]);
}

#[test]
fn basepri_and_basepri_max_mask_unimplemented_low_priority_bits() {
    let mut cpu = Cpu::new(1).unwrap();
    cpu.set_priority_bits(4);
    for (written, expected) in [
        (0x00u8, 0x00u8), // raw 0 -> ignored
        (0x72, 0x70),     // masks low nibble to 0x70
        (0x91, 0x70),     // weaker -> ignored
        (0x13, 0x10),     // stricter -> masks low nibble to 0x10
        (0x05, 0x00), // raw 0x05 != 0 and < 0x10 -> stores 0x05 & 0xf0 = 0x00 (Cortex-M7 silicon)
    ] {
        step(&mut cpu, 0x2000 | u16::from(written));
        wide(&mut cpu, 0xf380, 0x8812); // msr basepri_max, r0
        assert_eq!(cpu.basepri(), expected);
        assert_eq!(read_special(&mut cpu, 17), u32::from(expected));
    }
    step(&mut cpu, 0x203b);
    wide(&mut cpu, 0xf380, 0x8811); // msr basepri, r0
    assert_eq!(cpu.basepri(), 0x30);
    assert_eq!(read_special(&mut cpu, 17), 0x30);
}
