	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_remat_probe
	.p2align	2
_remat_probe:
Lremat_probe_begin:
	; regalloc: v0=x19 v1=x20 v2=x21 v3=x22 v4=x23 v5=x24 v6=x25 v8=x26 v9=x9 v14=x9 v15=x9 v16=x9 v18=x10
	.cfi_startproc
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	sub	sp, sp, #80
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
	mov	x19, x0
	mov	x20, x1
Lremat_probe_block0:
	; v2 = iconst.i64 0
	movz	x21, #0x0
	; v3 = iconst.i64 17
	movz	x22, #0x11
	; v4 = iconst.i64 31
	movz	x23, #0x1f
	; v5 = iconst.i64 255
	movz	x24, #0xff
	; v6 = iconst.i64 65535
	movz	x25, #0xffff
	; call @clobber()
	bl	_clobber
	; v8 = select v0, v2, v1
	cmp	x19, #0
	csel	x26, x20, xzr, eq
	; v9 = call @remat_sum(v8, v3, v4, v5, v6, v2, v3, v4, v5, v6)
	str	x24, [sp, #0]
	str	x25, [sp, #8]
	mov	x0, x26
	mov	x1, x22
	mov	x2, x23
	mov	x3, x24
	mov	x4, x25
	mov	x5, x21
	mov	x6, x22
	mov	x7, x23
	bl	_remat_sum
	mov	x9, x0
	; v18 = select v0, v3, v4
	cmp	x19, #0
	csel	x10, x22, x23, ne
	; v14 = iadd v8, v9
	add	x9, x26, x9
	; v15 = iadd v14, v18
	add	x9, x9, x10
	; v16 = iadd v1, v15
	add	x9, x20, x9
	; return v16
	mov	x0, x9
	ldp	x26, x25, [x29, #-64]
	ldp	x24, x23, [x29, #-48]
	ldp	x22, x21, [x29, #-32]
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lremat_probe_end:
	.cfi_endproc
	.section	__TEXT,__text
	.globl	_remat_shift
	.p2align	2
_remat_shift:
Lremat_shift_begin:
	; regalloc: v0=x19:x20 v2=x9:x10
	.cfi_startproc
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
Lremat_shift_block0:
	; v1 = iconst.i64 7
	; call @clobber()
	bl	_clobber
	; v2 = shl v0, v1
	mov	x0, x19
	mov	x1, x20
	extr	x5, x1, x0, #57
	lsl	x4, x0, #7
	mov	x9, x4
	mov	x10, x5
	; return v2
	mov	x0, x9
	mov	x1, x10
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lremat_shift_end:
	.cfi_endproc
	.subsections_via_symbols
