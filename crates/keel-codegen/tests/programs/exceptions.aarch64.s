	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_catch
	.p2align	2
_k_catch:
Lk_catch_begin:
	; regalloc: v0=x9 v1=x10 v2=x19 v3=x9 v4=x10 v5=x9 v6=x9 v7=x20 v8=x9 v9=x10 v11=x20 v12=x9 v13=x9 v14=x9 v15=x9
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_catch_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	x20, x19, [sp, #-16]!
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	mov	x9, x0
Lk_catch_block0:
	; v1 = iconst.i32 7
	; v2 = iadd v0, v1
	add	w19, w9, #7
	; v3 = invoke @c_may_throw(v0), block1, block2
	mov	x0, x9
Lk_catch_inst2_begin:
	bl	_c_may_throw
Lk_catch_inst2_end:
	mov	x9, x0
	b	Lk_catch_block1
Lk_catch_block2:
	; v6, v7 = landingpad catch @_ZTIi, catch null
	mov	x9, x0
	mov	x20, x1
	; v8 = call @__cxa_begin_catch(v6)
	mov	x0, x9
	bl	___cxa_begin_catch
	mov	x9, x0
	; v9 = eh_typeid @_ZTIi
	movz	w10, #0x1
	; v10 = icmp.eq v7, v9
	; brif v10, block3, block4
	cmp	w20, w10
	b.eq	Lk_catch_block3
Lk_catch_block4:
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; v15 = iconst.i32 -1
	movn	w9, #0x0
	; return v15
	mov	x0, x9
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_catch_block3:
	; v11 = load.i32 v8
	ldr	w20, [x9]
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; v12 = iconst.i32 1000
	; v13 = iadd v11, v12
	add	w9, w20, #1000
	; v14 = iadd v13, v2
	add	w9, w9, w19
	; return v14
	mov	x0, x9
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_catch_block1:
	; v4 = iconst.i32 1
	; v5 = iadd v3, v4
	add	w9, w9, #1
	; return v5
	mov	x0, x9
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_catch_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_catch:
Lk_catch_lsda:
	.byte	255
	.byte	155
	.uleb128	Lk_catch_ttbase-Lk_catch_ttref
Lk_catch_ttref:
	.byte	1
	.uleb128	Lk_catch_cst_end-Lk_catch_cst_begin
Lk_catch_cst_begin:
	.uleb128	Lk_catch_begin-Lk_catch_begin
	.uleb128	Lk_catch_inst2_begin-Lk_catch_begin
	.byte	0, 0
	.uleb128	Lk_catch_inst2_begin-Lk_catch_begin
	.uleb128	Lk_catch_inst2_end-Lk_catch_inst2_begin
	.uleb128	Lk_catch_block2-Lk_catch_begin
	.uleb128	1
	.uleb128	Lk_catch_inst2_end-Lk_catch_begin
	.uleb128	Lk_catch_end-Lk_catch_inst2_end
	.byte	0, 0
Lk_catch_cst_end:
	.byte	1, 1, 2, 0
	.p2align	2
	.long	0
Lk_catch_tt0:
	.long	__ZTIi@GOT-Lk_catch_tt0
Lk_catch_ttbase:
	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_cleanup
	.p2align	2
_k_cleanup:
Lk_cleanup_begin:
	; regalloc: v0=x9 v1=x10 v2=x19 v3=x9 v4=x9 v5=x10 v6=x10 v7=x11 v8=x11
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_cleanup_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	x20, x19, [sp, #-16]!
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	mov	x9, x0
Lk_cleanup_block0:
	; v1 = iconst.i32 100
	; v2 = iadd v0, v1
	add	w19, w9, #100
	; v3 = invoke @c_may_throw(v0), block1, block2
	mov	x0, x9
Lk_cleanup_inst2_begin:
	bl	_c_may_throw
Lk_cleanup_inst2_end:
	mov	x9, x0
Lk_cleanup_block1:
	; return v3
	mov	x0, x9
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_cleanup_block2:
	; v4, v5 = landingpad cleanup
	mov	x9, x0
	mov	x10, x1
	; v6 = symbol_addr @cleanups
	adrp	x10, _cleanups@PAGE
	add	x10, x10, _cleanups@PAGEOFF
	; v7 = load.i32 v6
	ldr	w11, [x10]
	; v8 = iadd v7, v2
	add	w11, w11, w19
	; store v8, v6
	str	w11, [x10]
	; call @_Unwind_Resume(v4)
	mov	x0, x9
	bl	__Unwind_Resume
	; trap
	brk	#1
Lk_cleanup_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_cleanup:
Lk_cleanup_lsda:
	.byte	255
	.byte	255
	.byte	1
	.uleb128	Lk_cleanup_cst_end-Lk_cleanup_cst_begin
Lk_cleanup_cst_begin:
	.uleb128	Lk_cleanup_begin-Lk_cleanup_begin
	.uleb128	Lk_cleanup_inst2_begin-Lk_cleanup_begin
	.byte	0, 0
	.uleb128	Lk_cleanup_inst2_begin-Lk_cleanup_begin
	.uleb128	Lk_cleanup_inst2_end-Lk_cleanup_inst2_begin
	.uleb128	Lk_cleanup_block2-Lk_cleanup_begin
	.uleb128	0
	.uleb128	Lk_cleanup_inst2_end-Lk_cleanup_begin
	.uleb128	Lk_cleanup_end-Lk_cleanup_inst2_end
	.byte	0, 0
Lk_cleanup_cst_end:
	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_two
	.p2align	2
_k_two:
Lk_two_begin:
	; regalloc: v0=x9 v1=x19 v2=x20 v3=x21 v4=x19 v5=x9 v6=x10 v7=x9 v8=x9 v9=x10 v10=x9 v11=x9 v12=x9 v13=x10 v14=x9 v15=x9
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_two_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	x22, x21, [sp, #-32]!
	stp	x20, x19, [x29, #-16]
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	.cfi_offset x21, -40
	.cfi_offset x22, -48
	mov	x9, x0
	mov	x19, x1
	mov	x20, x2
Lk_two_block0:
	; v3 = invoke @c_may_throw(v0), block1, block3
	mov	x0, x9
Lk_two_inst0_begin:
	bl	_c_may_throw
Lk_two_inst0_end:
	mov	x21, x0
	b	Lk_two_block1
Lk_two_block3:
	; v8, v9 = landingpad catch null
	mov	x9, x0
	mov	x10, x1
	; v10 = call @__cxa_begin_catch(v8)
	mov	x0, x9
	bl	___cxa_begin_catch
	mov	x9, x0
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; v11 = iconst.i32 100
	movz	w9, #0x64
	; return v11
	mov	x0, x9
	ldp	x22, x21, [x29, #-32]
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_two_block1:
	; v4 = call @c_may_throw(v1)
	mov	x0, x19
	bl	_c_may_throw
	mov	x19, x0
	; v5 = invoke @c_may_throw(v2), block2, block4
	mov	x0, x20
Lk_two_inst2_begin:
	bl	_c_may_throw
Lk_two_inst2_end:
	mov	x9, x0
	b	Lk_two_block2
Lk_two_block4:
	; v12, v13 = landingpad catch null
	mov	x9, x0
	mov	x10, x1
	; v14 = call @__cxa_begin_catch(v12)
	mov	x0, x9
	bl	___cxa_begin_catch
	mov	x9, x0
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; v15 = iconst.i32 200
	movz	w9, #0xc8
	; return v15
	mov	x0, x9
	ldp	x22, x21, [x29, #-32]
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_two_block2:
	; v6 = iadd v3, v4
	add	w10, w21, w19
	; v7 = iadd v6, v5
	add	w9, w10, w9
	; return v7
	mov	x0, x9
	ldp	x22, x21, [x29, #-32]
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_two_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_two:
Lk_two_lsda:
	.byte	255
	.byte	155
	.uleb128	Lk_two_ttbase-Lk_two_ttref
Lk_two_ttref:
	.byte	1
	.uleb128	Lk_two_cst_end-Lk_two_cst_begin
Lk_two_cst_begin:
	.uleb128	Lk_two_begin-Lk_two_begin
	.uleb128	Lk_two_inst0_begin-Lk_two_begin
	.byte	0, 0
	.uleb128	Lk_two_inst0_begin-Lk_two_begin
	.uleb128	Lk_two_inst0_end-Lk_two_inst0_begin
	.uleb128	Lk_two_block3-Lk_two_begin
	.uleb128	1
	.uleb128	Lk_two_inst0_end-Lk_two_begin
	.uleb128	Lk_two_inst2_begin-Lk_two_inst0_end
	.byte	0, 0
	.uleb128	Lk_two_inst2_begin-Lk_two_begin
	.uleb128	Lk_two_inst2_end-Lk_two_inst2_begin
	.uleb128	Lk_two_block4-Lk_two_begin
	.uleb128	3
	.uleb128	Lk_two_inst2_end-Lk_two_begin
	.uleb128	Lk_two_end-Lk_two_inst2_end
	.byte	0, 0
Lk_two_cst_end:
	.byte	1, 0, 1, 0
	.p2align	2
	.long	0
Lk_two_ttbase:
	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_invoke_storage
	.p2align	2
_k_invoke_storage:
Lk_invoke_storage_begin:
	; regalloc: v0=x9 v1=x10 v2=x11 v3=x19 v4=x12 v5=x12 v6=x13 v7=x14 v8=x15 v9=x20 v10=x21 v11=x22 v12=x23 v13=x9 v14=x9 v15=x10 v16=x9 v17=x9
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_invoke_storage_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	sub	sp, sp, #128
	stp	x20, x19, [x29, #-16]
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	stp	x22, x21, [x29, #-32]
	.cfi_offset x21, -40
	.cfi_offset x22, -48
	stp	x24, x23, [x29, #-48]
	.cfi_offset x23, -56
	.cfi_offset x24, -64
	mov	x9, x0
	mov	x10, x1
	mov	x11, x2
Lk_invoke_storage_block0:
	; v3 = stack_addr ss0
	add	x19, sp, #64
	; v4 = iconst.i64 1234
	movz	x12, #0x4d2
	; store v4, v3
	str	x12, [sp, #64]
	; v5 = iconst.i64 1
	movz	x12, #0x1
	; v6 = iconst.i64 2
	movz	x13, #0x2
	; v7 = iconst.i64 3
	movz	x14, #0x3
	; v8 = iconst.i64 4
	movz	x15, #0x4
	; v9 = iconst.i64 5
	movz	x20, #0x5
	; v10 = iconst.i64 6
	movz	x21, #0x6
	; v11 = iconst.i64 7
	movz	x22, #0x7
	; v12 = iconst.i64 8
	movz	x23, #0x8
	; invoke @c_invoke_storage(v0, v5, v6, v7, v8, v9, v10, v11, v12, v1, v2, v3), block1, block2
	str	x9, [sp, #56]
	ldr	x17, [x10, #0]
	str	x17, [sp, #32]
	ldr	x17, [x10, #8]
	str	x17, [sp, #40]
	ldr	x17, [x10, #16]
	str	x17, [sp, #48]
	add	x16, sp, #32
	str	x16, [sp, #0]
	str	w11, [sp, #8]
	str	x19, [sp, #16]
	mov	x0, x12
	mov	x1, x13
	mov	x2, x14
	mov	x3, x15
	mov	x4, x20
	mov	x5, x21
	mov	x6, x22
	mov	x7, x23
Lk_invoke_storage_inst11_begin:
	bl	_c_invoke_storage
Lk_invoke_storage_inst11_end:
	ldr	x16, [sp, #56]
	str	x0, [x16, #0]
	str	x1, [x16, #8]
	b	Lk_invoke_storage_block1
Lk_invoke_storage_block2:
	; v14, v15 = landingpad catch null
	mov	x9, x0
	mov	x10, x1
	; v16 = call @__cxa_begin_catch(v14)
	mov	x0, x9
	bl	___cxa_begin_catch
	mov	x9, x0
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; v17 = load.i64 v3
	ldr	x9, [sp, #64]
	; return v17
	mov	x0, x9
	ldp	x24, x23, [x29, #-48]
	ldp	x22, x21, [x29, #-32]
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_invoke_storage_block1:
	; v13 = load.i64 v3
	ldr	x9, [sp, #64]
	; return v13
	mov	x0, x9
	ldp	x24, x23, [x29, #-48]
	ldp	x22, x21, [x29, #-32]
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_invoke_storage_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_invoke_storage:
Lk_invoke_storage_lsda:
	.byte	255
	.byte	155
	.uleb128	Lk_invoke_storage_ttbase-Lk_invoke_storage_ttref
Lk_invoke_storage_ttref:
	.byte	1
	.uleb128	Lk_invoke_storage_cst_end-Lk_invoke_storage_cst_begin
Lk_invoke_storage_cst_begin:
	.uleb128	Lk_invoke_storage_begin-Lk_invoke_storage_begin
	.uleb128	Lk_invoke_storage_inst11_begin-Lk_invoke_storage_begin
	.byte	0, 0
	.uleb128	Lk_invoke_storage_inst11_begin-Lk_invoke_storage_begin
	.uleb128	Lk_invoke_storage_inst11_end-Lk_invoke_storage_inst11_begin
	.uleb128	Lk_invoke_storage_block2-Lk_invoke_storage_begin
	.uleb128	1
	.uleb128	Lk_invoke_storage_inst11_end-Lk_invoke_storage_begin
	.uleb128	Lk_invoke_storage_end-Lk_invoke_storage_inst11_end
	.byte	0, 0
Lk_invoke_storage_cst_end:
	.byte	1, 0
	.p2align	2
	.long	0
Lk_invoke_storage_ttbase:
	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_slot_pad
	.p2align	2
_k_slot_pad:
Lk_slot_pad_begin:
	; regalloc: v0=x9 v1=x19 v2=x20 v3=x9 v4=x9 v5=x10 v6=x9 v7=x9 v8=x9 v9=x10 v10=x9
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_slot_pad_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	sub	sp, sp, #32
	stp	x20, x19, [x29, #-16]
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	mov	x9, x0
Lk_slot_pad_block0:
	; v1 = stack_addr ss0
	; v2 = stack_addr ss1
	; intrinsic lifetime_start(v1)
	; store volatile v0, v1
	str	w9, [sp, #0]
	; v3 = invoke @c_may_throw(v0), block1, block2
	mov	x0, x9
Lk_slot_pad_inst4_begin:
	bl	_c_may_throw
Lk_slot_pad_inst4_end:
	mov	x9, x0
	b	Lk_slot_pad_block1
Lk_slot_pad_block2:
	; v4, v5 = landingpad catch null
	mov	x9, x0
	mov	x10, x1
	; v6 = call @__cxa_begin_catch(v4)
	mov	x0, x9
	bl	___cxa_begin_catch
	mov	x9, x0
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; intrinsic lifetime_start(v2)
	; v7 = iconst.i32 99
	movz	w9, #0x63
	; store volatile v7, v2
	str	w9, [sp, #4]
	; v8 = load.i32 volatile v1
	ldr	w9, [sp, #0]
	; v9 = load.i32 volatile v2
	ldr	w10, [sp, #4]
	; intrinsic lifetime_end(v2)
	; intrinsic lifetime_end(v1)
	; v10 = iadd v8, v9
	add	w9, w9, w10
	; return v10
	mov	x0, x9
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_slot_pad_block1:
	; intrinsic lifetime_end(v1)
	; return v3
	mov	x0, x9
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_slot_pad_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_slot_pad:
Lk_slot_pad_lsda:
	.byte	255
	.byte	155
	.uleb128	Lk_slot_pad_ttbase-Lk_slot_pad_ttref
Lk_slot_pad_ttref:
	.byte	1
	.uleb128	Lk_slot_pad_cst_end-Lk_slot_pad_cst_begin
Lk_slot_pad_cst_begin:
	.uleb128	Lk_slot_pad_begin-Lk_slot_pad_begin
	.uleb128	Lk_slot_pad_inst4_begin-Lk_slot_pad_begin
	.byte	0, 0
	.uleb128	Lk_slot_pad_inst4_begin-Lk_slot_pad_begin
	.uleb128	Lk_slot_pad_inst4_end-Lk_slot_pad_inst4_begin
	.uleb128	Lk_slot_pad_block2-Lk_slot_pad_begin
	.uleb128	1
	.uleb128	Lk_slot_pad_inst4_end-Lk_slot_pad_begin
	.uleb128	Lk_slot_pad_end-Lk_slot_pad_inst4_end
	.byte	0, 0
Lk_slot_pad_cst_end:
	.byte	1, 0
	.p2align	2
	.long	0
Lk_slot_pad_ttbase:
	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_through
	.p2align	2
_k_through:
Lk_through_begin:
	; regalloc: v0=x19 v1=d8 v2=x9 v3=x20 v4=x9 v5=x21 v6=x9 v7=x9 v8=x9 v9=x9 v10=x10 v11=x9
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_through_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	d9, d8, [sp, #-48]!
	stp	x20, x19, [x29, #-16]
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	stp	x22, x21, [x29, #-32]
	.cfi_offset x21, -40
	.cfi_offset x22, -48
	.cfi_offset d8, -56
	.cfi_offset d9, -64
	mov	x19, x0
	mov	v8.16b, v0.16b
Lk_through_block0:
	; v2 = iconst.i32 11
	; v3 = iadd v0, v2
	add	w20, w19, #11
	; v4 = iconst.i32 13
	; v5 = iadd v0, v4
	add	w21, w19, #13
	; v6 = call @c_may_throw(v0)
	mov	x0, x19
	bl	_c_may_throw
	mov	x9, x0
	; v7 = iadd v6, v0
	add	w9, w9, w19
	; v8 = iadd v7, v3
	add	w9, w9, w20
	; v9 = iadd v8, v5
	add	w9, w9, w21
	; v10 = fptosi.i32 v1
	fcvtzs	w10, d8
	; v11 = iadd v9, v10
	add	w9, w9, w10
	; return v11
	mov	x0, x9
	ldp	d9, d8, [x29, #-48]
	ldp	x22, x21, [x29, #-32]
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_through_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_through:
Lk_through_lsda:
	.byte	255
	.byte	255
	.byte	1
	.uleb128	Lk_through_cst_end-Lk_through_cst_begin
Lk_through_cst_begin:
	.uleb128	Lk_through_begin-Lk_through_begin
	.uleb128	Lk_through_end-Lk_through_begin
	.byte	0, 0
Lk_through_cst_end:
	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_restore
	.p2align	2
_k_restore:
Lk_restore_begin:
	; regalloc: v0=x9 v1=x10 v2=x19 v3=x10 v4=x20 v5=x10 v6=x21 v7=d8 v8=d19 v9=x9 v10=x9 v11=x10 v12=x9 v13=x9 v14=x9 v15=x10 v16=x9
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_restore_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	d9, d8, [sp, #-48]!
	stp	x20, x19, [x29, #-16]
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	stp	x22, x21, [x29, #-32]
	.cfi_offset x21, -40
	.cfi_offset x22, -48
	.cfi_offset d8, -56
	.cfi_offset d9, -64
	mov	x9, x0
Lk_restore_block0:
	; v1 = iconst.i32 1000
	; v2 = iadd v0, v1
	add	w19, w9, #1000
	; v3 = iconst.i32 2000
	; v4 = iadd v0, v3
	add	w20, w9, #2000
	; v5 = iconst.i32 3000
	; v6 = iadd v0, v5
	add	w21, w9, #3000
	; v7 = sitofp.f64 v0
	scvtf	d8, w9
	; v8 = fconst.f64 40.0
	movz	x16, #0x4044, lsl #48
	fmov	d19, x16
	; v9 = invoke @k_through(v0, v8), block1, block2
	mov	x0, x9
	mov	v0.16b, v19.16b
Lk_restore_inst8_begin:
	bl	_k_through
Lk_restore_inst8_end:
	mov	x9, x0
	b	Lk_restore_block1
Lk_restore_block2:
	; v10, v11 = landingpad catch null
	mov	x9, x0
	mov	x10, x1
	; v12 = call @__cxa_begin_catch(v10)
	mov	x0, x9
	bl	___cxa_begin_catch
	mov	x9, x0
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; v13 = iadd v2, v4
	add	w9, w19, w20
	; v14 = iadd v13, v6
	add	w9, w9, w21
	; v15 = fptosi.i32 v7
	fcvtzs	w10, d8
	; v16 = iadd v14, v15
	add	w9, w9, w10
	; return v16
	mov	x0, x9
	ldp	d9, d8, [x29, #-48]
	ldp	x22, x21, [x29, #-32]
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_restore_block1:
	; return v9
	mov	x0, x9
	ldp	d9, d8, [x29, #-48]
	ldp	x22, x21, [x29, #-32]
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_restore_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_restore:
Lk_restore_lsda:
	.byte	255
	.byte	155
	.uleb128	Lk_restore_ttbase-Lk_restore_ttref
Lk_restore_ttref:
	.byte	1
	.uleb128	Lk_restore_cst_end-Lk_restore_cst_begin
Lk_restore_cst_begin:
	.uleb128	Lk_restore_begin-Lk_restore_begin
	.uleb128	Lk_restore_inst8_begin-Lk_restore_begin
	.byte	0, 0
	.uleb128	Lk_restore_inst8_begin-Lk_restore_begin
	.uleb128	Lk_restore_inst8_end-Lk_restore_inst8_begin
	.uleb128	Lk_restore_block2-Lk_restore_begin
	.uleb128	1
	.uleb128	Lk_restore_inst8_end-Lk_restore_begin
	.uleb128	Lk_restore_end-Lk_restore_inst8_end
	.byte	0, 0
Lk_restore_cst_end:
	.byte	1, 0
	.p2align	2
	.long	0
Lk_restore_ttbase:
	.section	__TEXT,__text
	.globl	_cleanups
	.zerofill	__DATA,__bss,_cleanups,4,2
	.subsections_via_symbols
