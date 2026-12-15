	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_catch
	.p2align	2
_k_catch:
Lk_catch_begin:
	; regalloc: v0=x19 v2=x10 v3=x9 v5=x9 v6=x9 v7=x20 v8=x9 v9=x10 v11=x20 v13=x9 v14=x9 v15=x9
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
	mov	x19, x0
Lk_catch_block0:
	; v3 = invoke @c_may_throw(v0), block1, block2
	mov	x0, x19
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
	ldp	x20, x19, [sp, #0]
	add	sp, sp, #16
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
	; v1 = iconst.i32 7
	; v2 = iadd v0, v1
	add	w10, w19, #7
	; v14 = iadd v2, v13
	add	w9, w10, w9
	; return v14
	mov	x0, x9
	ldp	x20, x19, [sp, #0]
	add	sp, sp, #16
	ldp	x29, x30, [sp], #16
	ret
Lk_catch_block1:
	; v4 = iconst.i32 1
	; v5 = iadd v3, v4
	add	w9, w9, #1
	; return v5
	mov	x0, x9
	ldp	x20, x19, [sp, #0]
	add	sp, sp, #16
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
	; regalloc: v0=x19 v2=x12 v3=x9 v4=x9 v5=x10 v6=x10 v7=x11 v8=x11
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
	mov	x19, x0
Lk_cleanup_block0:
	; v3 = invoke @c_may_throw(v0), block1, block2
	mov	x0, x19
Lk_cleanup_inst2_begin:
	bl	_c_may_throw
Lk_cleanup_inst2_end:
	mov	x9, x0
Lk_cleanup_block1:
	; return v3
	mov	x0, x9
	ldp	x20, x19, [sp, #0]
	add	sp, sp, #16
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
	; v1 = iconst.i32 100
	; v2 = iadd v0, v1
	add	w12, w19, #100
	; v8 = iadd v2, v7
	add	w11, w12, w11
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
	ldp	x22, x21, [sp, #0]
	ldp	x20, x19, [sp, #16]
	add	sp, sp, #32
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
	ldp	x22, x21, [sp, #0]
	ldp	x20, x19, [sp, #16]
	add	sp, sp, #32
	ldp	x29, x30, [sp], #16
	ret
Lk_two_block2:
	; v6 = iadd v3, v4
	add	w10, w21, w19
	; v7 = iadd v5, v6
	add	w9, w9, w10
	; return v7
	mov	x0, x9
	ldp	x22, x21, [sp, #0]
	ldp	x20, x19, [sp, #16]
	add	sp, sp, #32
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
	; regalloc: v0=x9 v1=x10 v2=x11 v3=x12 v4=x13 v5=x13 v6=x14 v7=x15 v8=x19 v9=x20 v10=x21 v11=x22 v12=x23 v13=x9 v14=x9 v15=x10 v16=x9 v17=x9 v20=x9 v21=x9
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
	add	x12, sp, #64
	; v4 = iconst.i64 1234
	movz	x13, #0x4d2
	; store notrap v4, v3
	str	x13, [sp, #64]
	; v5 = iconst.i64 1
	movz	x13, #0x1
	; v6 = iconst.i64 2
	movz	x14, #0x2
	; v7 = iconst.i64 3
	movz	x15, #0x3
	; v8 = iconst.i64 4
	movz	x19, #0x4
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
	ldp	x17, x8, [x10, #0]
	stp	x17, x8, [sp, #32]
	ldr	x17, [x10, #16]
	str	x17, [sp, #48]
	add	x16, sp, #32
	str	x16, [sp, #0]
	str	w11, [sp, #8]
	str	x12, [sp, #16]
	mov	x0, x13
	mov	x1, x14
	mov	x2, x15
	mov	x3, x19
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
	; v20 = stack_addr ss0
	; v17 = load.i64 notrap v20
	ldr	x9, [sp, #64]
	; return v17
	mov	x0, x9
	ldp	x24, x23, [sp, #80]
	ldp	x22, x21, [sp, #96]
	ldp	x20, x19, [sp, #112]
	add	sp, sp, #128
	ldp	x29, x30, [sp], #16
	ret
Lk_invoke_storage_block1:
	; v21 = stack_addr ss0
	; v13 = load.i64 notrap v21
	ldr	x9, [sp, #64]
	; return v13
	mov	x0, x9
	ldp	x24, x23, [sp, #80]
	ldp	x22, x21, [sp, #96]
	ldp	x20, x19, [sp, #112]
	add	sp, sp, #128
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
	; regalloc: v0=x9 v1=x10 v2=x9 v3=x9 v4=x9 v5=x10 v6=x9 v7=x10 v8=x10 v9=x9 v10=x9 v13=x10
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_slot_pad_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	sub	sp, sp, #16
	mov	x9, x0
Lk_slot_pad_block0:
	; v1 = stack_addr ss0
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
	; v2 = stack_addr ss1
	; intrinsic lifetime_start(v2)
	; v7 = iconst.i32 99
	movz	w10, #0x63
	; store volatile v7, v2
	str	w10, [sp, #4]
	; v13 = stack_addr ss0
	; v8 = load.i32 volatile v13
	ldr	w10, [sp, #0]
	; v9 = load.i32 volatile v2
	ldr	w9, [sp, #4]
	; intrinsic lifetime_end(v2)
	; intrinsic lifetime_end(v13)
	; v10 = iadd v8, v9
	add	w9, w10, w9
	; return v10
	mov	x0, x9
	add	sp, sp, #16
	ldp	x29, x30, [sp], #16
	ret
Lk_slot_pad_block1:
	; v14 = stack_addr ss0
	; intrinsic lifetime_end(v14)
	; return v3
	mov	x0, x9
	add	sp, sp, #16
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
	; regalloc: v0=x19 v1=d8 v3=x20 v5=x21 v6=x9 v7=x9 v8=x9 v9=x9 v10=x10 v11=x9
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
	; v7 = iadd v0, v6
	add	w9, w19, w9
	; v8 = iadd v3, v7
	add	w9, w20, w9
	; v9 = iadd v5, v8
	add	w9, w21, w9
	; v10 = fptosi.i32 v1
	fcvtzs	w10, d8
	; v11 = iadd v9, v10
	add	w9, w9, w10
	; return v11
	mov	x0, x9
	ldp	d9, d8, [sp, #0]
	ldp	x22, x21, [sp, #16]
	ldp	x20, x19, [sp, #32]
	add	sp, sp, #48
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
	; regalloc: v0=x19 v2=x10 v4=x9 v6=x10 v7=d19 v8=d19 v9=x9 v10=x9 v11=x10 v12=x9 v13=x9 v14=x9 v15=x10 v16=x9
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_restore_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	x20, x19, [sp, #-16]!
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	mov	x19, x0
Lk_restore_block0:
	; v8 = fconst.f64 40.0
	movz	x16, #0x4044, lsl #48
	fmov	d19, x16
	; v9 = invoke @k_through(v0, v8), block1, block2
	mov	x0, x19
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
	; v3 = iconst.i32 2000
	; v4 = iadd v0, v3
	add	w9, w19, #2000
	; v1 = iconst.i32 1000
	; v2 = iadd v0, v1
	add	w10, w19, #1000
	; v13 = iadd v2, v4
	add	w9, w10, w9
	; v5 = iconst.i32 3000
	; v6 = iadd v0, v5
	add	w10, w19, #3000
	; v14 = iadd v6, v13
	add	w9, w10, w9
	; v7 = sitofp.f64 v0
	scvtf	d19, w19
	; v15 = fptosi.i32 v7
	fcvtzs	w10, d19
	; v16 = iadd v14, v15
	add	w9, w9, w10
	; return v16
	mov	x0, x9
	ldp	x20, x19, [sp, #0]
	add	sp, sp, #16
	ldp	x29, x30, [sp], #16
	ret
Lk_restore_block1:
	; return v9
	mov	x0, x9
	ldp	x20, x19, [sp, #0]
	add	sp, sp, #16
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
	.section	__TEXT,__text
	.globl	_k_edges
	.p2align	2
_k_edges:
Lk_edges_begin:
	; regalloc: v0=x19 v1=x20 v4=x20 v5=x9 v6=x19 v7=x9 v8=x9 v9=x20 v10=x10 v12=x9 v13=x20 v14=x19 v15=x9 v16=x10 v17=x9 v18=x9 v20=x9 v21=x9
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_edges_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	x20, x19, [sp, #-16]!
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	mov	x19, x0
	mov	x20, x1
Lk_edges_block0:
	; v2 = iconst.i32 0
	; v3 = icmp.slt v1, v2
	; brif v3, block1, block2
	tbnz	w20, #31, Lk_edges_block1
Lk_edges_block2:
	; v6 = isub v0, v1
	sub	w19, w19, w20
	; v7 = invoke @c_may_throw(v1), block3(v6, v7), block4(v1, v6)
	mov	x0, x20
Lk_edges_inst6_begin:
	bl	_c_may_throw
Lk_edges_inst6_end:
	mov	x9, x0
	mov	x20, x9
	mov	x9, x19
	b	Lk_edges_block3
Lk_edges_block1:
	; v4 = iadd v0, v1
	add	w20, w19, w20
	; v5 = invoke @c_may_throw(v0), block3(v5, v4), block4(v4, v0)
	mov	x0, x19
Lk_edges_inst4_begin:
	bl	_c_may_throw
Lk_edges_inst4_end:
	mov	x9, x0
	b	Lk_edges_block3
Lk_edges_block4:
	; v15, v16 = landingpad catch null
	mov	x9, x0
	mov	x10, x1
	; v17 = call @__cxa_begin_catch(v15)
	mov	x0, x9
	bl	___cxa_begin_catch
	mov	x9, x0
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; v18 = iconst.i32 100000
	movz	w9, #0x86a0
	movk	w9, #0x1, lsl #16
	; v19 = imul v13, v18
	; v20 = iadd v14, v19
	madd	w9, w20, w9, w19
	; v21 = ineg v20
	neg	w9, w9
	; return v21
	mov	x0, x9
	ldp	x20, x19, [sp, #0]
	add	sp, sp, #16
	ldp	x29, x30, [sp], #16
	ret
Lk_edges_block3:
	; v10 = iconst.i32 1000
	movz	w10, #0x3e8
	; v11 = imul v8, v10
	; v12 = iadd v9, v11
	madd	w9, w9, w10, w20
	; return v12
	mov	x0, x9
	ldp	x20, x19, [sp, #0]
	add	sp, sp, #16
	ldp	x29, x30, [sp], #16
	ret
Lk_edges_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_edges:
Lk_edges_lsda:
	.byte	255
	.byte	155
	.uleb128	Lk_edges_ttbase-Lk_edges_ttref
Lk_edges_ttref:
	.byte	1
	.uleb128	Lk_edges_cst_end-Lk_edges_cst_begin
Lk_edges_cst_begin:
	.uleb128	Lk_edges_begin-Lk_edges_begin
	.uleb128	Lk_edges_inst6_begin-Lk_edges_begin
	.byte	0, 0
	.uleb128	Lk_edges_inst6_begin-Lk_edges_begin
	.uleb128	Lk_edges_inst6_end-Lk_edges_inst6_begin
	.uleb128	Lk_edges_block4-Lk_edges_begin
	.uleb128	1
	.uleb128	Lk_edges_inst6_end-Lk_edges_begin
	.uleb128	Lk_edges_inst4_begin-Lk_edges_inst6_end
	.byte	0, 0
	.uleb128	Lk_edges_inst4_begin-Lk_edges_begin
	.uleb128	Lk_edges_inst4_end-Lk_edges_inst4_begin
	.uleb128	Lk_edges_block4-Lk_edges_begin
	.uleb128	1
	.uleb128	Lk_edges_inst4_end-Lk_edges_begin
	.uleb128	Lk_edges_end-Lk_edges_inst4_end
	.byte	0, 0
Lk_edges_cst_end:
	.byte	1, 0
	.p2align	2
	.long	0
Lk_edges_ttbase:
	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_swap
	.p2align	2
_k_swap:
Lk_swap_begin:
	; regalloc: v0=x9 v1=x10 v2=x11 v3=x19 v4=x20 v5=x9 v6=x21 v7=x22 v9=x23 v10=x9 v15=x9 v16=x10 v17=x9 v18=x9 v20=x10 v22=x10 v24=x9
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_swap_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	x24, x23, [sp, #-48]!
	stp	x20, x19, [x29, #-16]
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	stp	x22, x21, [x29, #-32]
	.cfi_offset x21, -40
	.cfi_offset x22, -48
	.cfi_offset x23, -56
	.cfi_offset x24, -64
	mov	x9, x0
	mov	x10, x1
Lk_swap_block0:
	; v2 = iconst.i32 0
	movz	w11, #0x0
	; jump block1(v0, v1, v0, v2, v1)
	mov	x19, x9
	mov	x20, x10
	mov	x21, x11
	mov	x22, x10
Lk_swap_block1:
	; v8 = iconst.i32 1
	; v9 = isub v5, v8
	sub	w23, w9, #1
	; v10 = invoke @c_may_throw(v9), block1(v4, v3, v9, v10, v6), block2
	mov	x0, x23
Lk_swap_inst4_begin:
	bl	_c_may_throw
Lk_swap_inst4_end:
	mov	x9, x0
	mov	x22, x21
	mov	x21, x9
	mov	x9, x23
	mov	x16, x19
	mov	x19, x20
	mov	x20, x16
	b	Lk_swap_block1
Lk_swap_block2:
	; v15, v16 = landingpad catch null
	mov	x9, x0
	mov	x10, x1
	; v17 = call @__cxa_begin_catch(v15)
	mov	x0, x9
	bl	___cxa_begin_catch
	mov	x9, x0
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; v18 = iconst.i32 100
	movz	w9, #0x64
	; v19 = imul v4, v18
	; v20 = iadd v3, v19
	madd	w10, w20, w9, w19
	; v21 = imul v20, v18
	; v22 = iadd v3, v21
	madd	w10, w10, w9, w19
	; v23 = imul v22, v18
	; v24 = iadd v7, v23
	madd	w9, w10, w9, w22
	; return v24
	mov	x0, x9
	ldp	x24, x23, [sp, #0]
	ldp	x22, x21, [sp, #16]
	ldp	x20, x19, [sp, #32]
	add	sp, sp, #48
	ldp	x29, x30, [sp], #16
	ret
Lk_swap_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_swap:
Lk_swap_lsda:
	.byte	255
	.byte	155
	.uleb128	Lk_swap_ttbase-Lk_swap_ttref
Lk_swap_ttref:
	.byte	1
	.uleb128	Lk_swap_cst_end-Lk_swap_cst_begin
Lk_swap_cst_begin:
	.uleb128	Lk_swap_begin-Lk_swap_begin
	.uleb128	Lk_swap_inst4_begin-Lk_swap_begin
	.byte	0, 0
	.uleb128	Lk_swap_inst4_begin-Lk_swap_begin
	.uleb128	Lk_swap_inst4_end-Lk_swap_inst4_begin
	.uleb128	Lk_swap_block2-Lk_swap_begin
	.uleb128	1
	.uleb128	Lk_swap_inst4_end-Lk_swap_begin
	.uleb128	Lk_swap_end-Lk_swap_inst4_end
	.byte	0, 0
Lk_swap_cst_end:
	.byte	1, 0
	.p2align	2
	.long	0
Lk_swap_ttbase:
	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_kinds
	.p2align	2
_k_kinds:
Lk_kinds_begin:
	; regalloc: v0=x9 v1=d8 v2=d19 v3=d9 v5=x9 v9=x9 v10=d19 v11=d19 v15=x9 v16=x10 v17=x9 v18=d19 v19=d20 v20=d19 v21=d19
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_kinds_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	d9, d8, [sp, #-16]!
	.cfi_offset d8, -24
	.cfi_offset d9, -32
	mov	x9, x0
	mov	v8.16b, v0.16b
Lk_kinds_block0:
	; v2 = fconst.f64 0.5
	fmov	d19, #0.5
	; v3 = fadd v1, v2
	fadd	d9, d8, d19
	; v4 = iconst.i32 77
	; v5 = invoke @c_may_throw(v0), block1, block2
	mov	x0, x9
Lk_kinds_inst3_begin:
	bl	_c_may_throw
Lk_kinds_inst3_end:
	mov	x9, x0
	b	Lk_kinds_block1
Lk_kinds_block2:
	; v15, v16 = landingpad catch null
	mov	x9, x0
	mov	x10, x1
	; v17 = call @__cxa_begin_catch(v15)
	mov	x0, x9
	bl	___cxa_begin_catch
	mov	x9, x0
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; v18 = fconst.f64 77.0
	movz	x16, #0x4000, lsl #32
	movk	x16, #0x4053, lsl #48
	fmov	d19, x16
	; v19 = fadd v3, v3
	fadd	d20, d9, d9
	; v20 = fadd v19, v18
	fadd	d19, d20, d19
	; v21 = fsub v20, v1
	fsub	d19, d19, d8
	; return v21
	mov	v0.16b, v19.16b
	ldp	d9, d8, [sp, #0]
	add	sp, sp, #16
	ldp	x29, x30, [sp], #16
	ret
Lk_kinds_block1:
	; v9 = iadd v5, v4
	add	w9, w9, #77
	; v10 = sitofp.f64 v9
	scvtf	d19, w9
	; v11 = fadd v10, v3
	fadd	d19, d19, d9
	; return v11
	mov	v0.16b, v19.16b
	ldp	d9, d8, [sp, #0]
	add	sp, sp, #16
	ldp	x29, x30, [sp], #16
	ret
Lk_kinds_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_kinds:
Lk_kinds_lsda:
	.byte	255
	.byte	155
	.uleb128	Lk_kinds_ttbase-Lk_kinds_ttref
Lk_kinds_ttref:
	.byte	1
	.uleb128	Lk_kinds_cst_end-Lk_kinds_cst_begin
Lk_kinds_cst_begin:
	.uleb128	Lk_kinds_begin-Lk_kinds_begin
	.uleb128	Lk_kinds_inst3_begin-Lk_kinds_begin
	.byte	0, 0
	.uleb128	Lk_kinds_inst3_begin-Lk_kinds_begin
	.uleb128	Lk_kinds_inst3_end-Lk_kinds_inst3_begin
	.uleb128	Lk_kinds_block2-Lk_kinds_begin
	.uleb128	1
	.uleb128	Lk_kinds_inst3_end-Lk_kinds_begin
	.uleb128	Lk_kinds_end-Lk_kinds_inst3_end
	.byte	0, 0
Lk_kinds_cst_end:
	.byte	1, 0
	.p2align	2
	.long	0
Lk_kinds_ttbase:
	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_rotate
	.p2align	2
_k_rotate:
Lk_rotate_begin:
	; regalloc: v0=x9 v1=x10 v3=x11 v4=x12 v5=x13 v6=x14 v7=x15 v8=x19 v9=x20 v10=x21 v11=x22 v12=x23 v13=x24 v14=[sp, #0] v15=[sp, #8] v16=[sp, #16] v17=x22 v18=x23 v19=x24 v20=x25 v21=x26 v22=x27 v23=x28 v24=x19 v25=x20 v26=x10 v28=x21 v29=x9 v42=x9 v43=x10 v44=x9 v47=x10 v49=x10 v51=x10 v53=x10 v55=x10 v57=x10 v59=x10 v61=x10 v63=x10 v65=x10 v67=x9 v69=x9
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_rotate_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	sub	sp, sp, #112
	stp	x20, x19, [x29, #-16]
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	stp	x22, x21, [x29, #-32]
	.cfi_offset x21, -40
	.cfi_offset x22, -48
	stp	x24, x23, [x29, #-48]
	.cfi_offset x23, -56
	.cfi_offset x24, -64
	stp	x26, x25, [x29, #-64]
	.cfi_offset x25, -72
	.cfi_offset x26, -80
	stp	x28, x27, [x29, #-80]
	.cfi_offset x27, -88
	.cfi_offset x28, -96
	mov	x9, x0
	mov	x10, x1
Lk_rotate_block0:
	; v2 = iconst.i32 3
	; v3 = iadd v0, v2
	add	w11, w9, #3
	; v4 = iadd v3, v2
	add	w12, w11, #3
	; v5 = iadd v4, v2
	add	w13, w12, #3
	; v6 = iadd v5, v2
	add	w14, w13, #3
	; v7 = iadd v6, v2
	add	w15, w14, #3
	; v8 = iadd v7, v2
	add	w19, w15, #3
	; v9 = iadd v8, v2
	add	w20, w19, #3
	; v10 = iadd v9, v2
	add	w21, w20, #3
	; v11 = iadd v10, v2
	add	w22, w21, #3
	; v12 = iadd v11, v2
	add	w23, w22, #3
	; v13 = iadd v12, v2
	add	w24, w23, #3
	; jump block1(v0, v3, v4, v5, v6, v7, v8, v9, v10, v11, v12, v13, v1)
	str	x9, [sp, #0]
	str	x11, [sp, #8]
	str	x12, [sp, #16]
	mov	x25, x19
	mov	x26, x20
	mov	x27, x21
	mov	x28, x22
	mov	x22, x13
	mov	x19, x23
	mov	x23, x14
	mov	x20, x24
	mov	x24, x15
Lk_rotate_block1:
	; v27 = iconst.i32 1
	; v28 = isub v26, v27
	sub	w21, w10, #1
	; v29 = invoke @c_may_throw(v28), block1(v15, v16, v17, v18, v19, v20, v21, v22, v23, v24, v25, v14, v28), block2
	mov	x0, x21
Lk_rotate_inst15_begin:
	bl	_c_may_throw
Lk_rotate_inst15_end:
	mov	x9, x0
	mov	x10, x21
	ldr	x16, [sp, #0]
	ldr	x17, [sp, #8]
	str	x17, [sp, #0]
	ldr	x17, [sp, #16]
	str	x17, [sp, #8]
	str	x22, [sp, #16]
	mov	x22, x23
	mov	x23, x24
	mov	x24, x25
	mov	x25, x26
	mov	x26, x27
	mov	x27, x28
	mov	x28, x19
	mov	x19, x20
	mov	x20, x16
	b	Lk_rotate_block1
Lk_rotate_block2:
	; v42, v43 = landingpad catch null
	mov	x9, x0
	mov	x10, x1
	; v44 = call @__cxa_begin_catch(v42)
	mov	x0, x9
	bl	___cxa_begin_catch
	mov	x9, x0
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; v69 = iconst.i32 3
	movz	w9, #0x3
	; v46 = imul v25, v69
	; v47 = iadd v24, v46
	madd	w10, w20, w9, w19
	; v48 = imul v47, v69
	; v49 = iadd v23, v48
	madd	w10, w10, w9, w28
	; v50 = imul v49, v69
	; v51 = iadd v22, v50
	madd	w10, w10, w9, w27
	; v52 = imul v51, v69
	; v53 = iadd v21, v52
	madd	w10, w10, w9, w26
	; v54 = imul v53, v69
	; v55 = iadd v20, v54
	madd	w10, w10, w9, w25
	; v56 = imul v55, v69
	; v57 = iadd v19, v56
	madd	w10, w10, w9, w24
	; v58 = imul v57, v69
	; v59 = iadd v18, v58
	madd	w10, w10, w9, w23
	; v60 = imul v59, v69
	; v61 = iadd v17, v60
	madd	w10, w10, w9, w22
	; v62 = imul v61, v69
	; v63 = iadd v16, v62
	ldr	x16, [sp, #16]
	madd	w10, w10, w9, w16
	; v64 = imul v63, v69
	; v65 = iadd v15, v64
	ldr	x16, [sp, #8]
	madd	w10, w10, w9, w16
	; v66 = imul v65, v69
	; v67 = iadd v14, v66
	ldr	x16, [sp, #0]
	madd	w9, w10, w9, w16
	; return v67
	mov	x0, x9
	ldp	x28, x27, [sp, #32]
	ldp	x26, x25, [sp, #48]
	ldp	x24, x23, [sp, #64]
	ldp	x22, x21, [sp, #80]
	ldp	x20, x19, [sp, #96]
	add	sp, sp, #112
	ldp	x29, x30, [sp], #16
	ret
Lk_rotate_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_rotate:
Lk_rotate_lsda:
	.byte	255
	.byte	155
	.uleb128	Lk_rotate_ttbase-Lk_rotate_ttref
Lk_rotate_ttref:
	.byte	1
	.uleb128	Lk_rotate_cst_end-Lk_rotate_cst_begin
Lk_rotate_cst_begin:
	.uleb128	Lk_rotate_begin-Lk_rotate_begin
	.uleb128	Lk_rotate_inst15_begin-Lk_rotate_begin
	.byte	0, 0
	.uleb128	Lk_rotate_inst15_begin-Lk_rotate_begin
	.uleb128	Lk_rotate_inst15_end-Lk_rotate_inst15_begin
	.uleb128	Lk_rotate_block2-Lk_rotate_begin
	.uleb128	1
	.uleb128	Lk_rotate_inst15_end-Lk_rotate_begin
	.uleb128	Lk_rotate_end-Lk_rotate_inst15_end
	.byte	0, 0
Lk_rotate_cst_end:
	.byte	1, 0
	.p2align	2
	.long	0
Lk_rotate_ttbase:
	.section	__TEXT,__text
	.globl	_cleanups
	.zerofill	__DATA,__bss,_cleanups,4,2
	.subsections_via_symbols
