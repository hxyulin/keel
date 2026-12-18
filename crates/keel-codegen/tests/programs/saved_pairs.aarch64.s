	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_p_args
	.p2align	2
_p_args:
Lp_args_begin:
	; regalloc: v0=x19 v1=x20 v2=x21 v3=x22 v4=x9 v5=x9 v6=x9 v7=x9
	.cfi_startproc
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
	mov	x19, x0
Lp_args_block0:
	; v1 = iconst.i64 1
	movz	x20, #0x1
	; v2 = iconst.i64 0
	movz	x21, #0x0
	; v3 = call @p_callee(v1, v2, v0)
	mov	x0, x20
	mov	x1, x21
	mov	x2, x19
	bl	_p_callee
	mov	x22, x0
	; v4 = iconst.i64 8
	; v5 = ptradd v0, v4
	add	x9, x19, #8
	; v6 = call @p_callee(v1, v2, v5)
	mov	x0, x20
	mov	x1, x21
	mov	x2, x9
	bl	_p_callee
	mov	x9, x0
	; v7 = iadd v3, v6
	add	x9, x22, x9
	; return v7
	mov	x0, x9
	ldp	x22, x21, [sp, #0]
	ldp	x20, x19, [sp, #16]
	add	sp, sp, #32
	ldp	x29, x30, [sp], #16
	ret
Lp_args_end:
	.cfi_endproc
	.section	__TEXT,__text
	.globl	_p_wrap
	.p2align	2
_p_wrap:
Lp_wrap_begin:
	; regalloc: v0=x9 v1=x10 v2=x11 v3=x12 v4=x13 v5=x14 v6=x15 v7=x19
	.cfi_startproc
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	x20, x19, [sp, #-16]!
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	mov	x9, x0
	mov	x10, x1
	mov	x11, x2
	mov	x12, x3
	mov	x13, x4
	mov	x14, x5
	mov	x15, x6
	mov	x19, x7
Lp_wrap_block0:
	; call @p_body(v0, v1, v2, v3, v4, v5, v6, v7)
	mov	x0, x9
	mov	x1, x10
	mov	x2, x11
	mov	x3, x12
	mov	x4, x13
	mov	x5, x14
	mov	x6, x15
	mov	x7, x19
	bl	_p_body
	; return
	ldp	x20, x19, [sp, #0]
	add	sp, sp, #16
	ldp	x29, x30, [sp], #16
	ret
Lp_wrap_end:
	.cfi_endproc
	.section	__TEXT,__text
	.globl	_p_slot
	.p2align	2
_p_slot:
Lp_slot_begin:
	; regalloc: v0=x19 v1=x9 v2=x21 v3=x20 v4=x9 v5=x10 v6=x9 v7=x9 v8=x9
	.cfi_startproc
	sub	sp, sp, #48
	stp	x20, x19, [sp, #16]
	stp	x29, x30, [sp, #32]
	add	x29, sp, #32
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	.cfi_offset x19, -24
	.cfi_offset x20, -32
	mov	x19, x0
	mov	x9, x1
Lp_slot_block0:
	; v2 = stack_addr ss0
	; store v0, v2
	str	x19, [sp, #0]
	; v3 = iadd v0, v0
	add	x20, x19, x19
	; v4 = call @p_callee(v0, v0, v1)
	mov	x0, x19
	mov	x1, x19
	mov	x2, x9
	bl	_p_callee
	mov	x9, x0
	; v5 = load.i64 v2
	ldr	x10, [sp, #0]
	; v6 = iadd v4, v5
	add	x9, x9, x10
	; v7 = iadd v6, v3
	add	x9, x9, x20
	; v8 = iadd v7, v0
	add	x9, x9, x19
	; return v8
	mov	x0, x9
	ldp	x20, x19, [sp, #16]
	ldp	x29, x30, [sp, #32]
	add	sp, sp, #48
	ret
Lp_slot_end:
	.cfi_endproc
	.section	__TEXT,__text
	.globl	_p_pinned
	.p2align	2
_p_pinned:
Lp_pinned_begin:
	; regalloc: v0=x21 v1=x9 v2=x9 v3=x9
	.cfi_startproc
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	d11, d10, [sp, #-32]!
	stp	x22, x21, [x29, #-16]
	.cfi_offset x21, -24
	.cfi_offset x22, -32
	.cfi_offset d10, -40
	.cfi_offset d11, -48
	mov	x21, x0
	mov	x9, x1
Lp_pinned_block0:
	; asm "mov x22, xzr\n movi d11, #0", "~{x22},~{v11}"()
	mov x22, xzr
	movi d11, #0
	; v2 = call @p_callee(v0, v0, v1)
	mov	x0, x21
	mov	x1, x21
	mov	x2, x9
	bl	_p_callee
	mov	x9, x0
	; v3 = iadd v2, v0
	add	x9, x9, x21
	; return v3
	mov	x0, x9
	ldp	d11, d10, [x29, #-32]
	ldp	x22, x21, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lp_pinned_end:
	.cfi_endproc
	.section	__TEXT,__text
	.globl	_p_float
	.p2align	2
_p_float:
Lp_float_begin:
	; regalloc: v0=d10 v1=d19 v2=d19
	.cfi_startproc
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	d11, d10, [sp, #-16]!
	.cfi_offset d10, -24
	.cfi_offset d11, -32
	mov	v10.16b, v0.16b
Lp_float_block0:
	; asm "movi d11, #0", "~{v11}"()
	movi d11, #0
	; v1 = call @p_scale(v0)
	mov	v0.16b, v10.16b
	bl	_p_scale
	mov	v19.16b, v0.16b
	; v2 = fadd v1, v0
	fadd	d19, d19, d10
	; return v2
	mov	v0.16b, v19.16b
	ldp	d11, d10, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lp_float_end:
	.cfi_endproc
	.section	__TEXT,__text
	.globl	_p_wide
	.p2align	2
_p_wide:
Lp_wide_begin:
	; regalloc: v0=x9 v1=x10 v2=x19:x20 v3=x21:x22 v4=x9 v5=x10:x11 v6=x10:x11 v7=x10 v8=x9
	.cfi_startproc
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
	mov	x10, x1
Lp_wide_block0:
	; v2 = iconst.i128 68
	movz	x4, #0x44
	movz	x5, #0x0
	mov	x19, x4
	mov	x20, x5
	; v3 = uext.i128 v0
	mov	x0, x9
	mov	x4, x0
	mov	x5, #0
	mov	x21, x4
	mov	x22, x5
	; v4 = call @p_callee(v0, v0, v1)
	mov	x0, x9
	mov	x1, x9
	mov	x2, x10
	bl	_p_callee
	mov	x9, x0
	; v5 = shl v3, v2
	mov	x0, x21
	mov	x1, x22
	lsl	x5, x0, #4
	mov	x4, #0
	mov	x10, x4
	mov	x11, x5
	; v6 = ushr v5, v2
	mov	x0, x10
	mov	x1, x11
	lsr	x4, x1, #4
	mov	x5, #0
	mov	x10, x4
	mov	x11, x5
	; v7 = trunc.i64 v6
	; v8 = iadd v7, v4
	add	x9, x10, x9
	; return v8
	mov	x0, x9
	ldp	x22, x21, [sp, #0]
	ldp	x20, x19, [sp, #16]
	add	sp, sp, #32
	ldp	x29, x30, [sp], #16
	ret
Lp_wide_end:
	.cfi_endproc
	.subsections_via_symbols
