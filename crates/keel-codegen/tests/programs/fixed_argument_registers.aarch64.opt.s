	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_k_asm_mix
	.p2align	2
_k_asm_mix:
Lk_asm_mix_begin:
	; regalloc: v0=x9 v1=x10 v2=x11 v3=x12 v4=x13 v5=x14 v6=x15 v7=x19 v8=x20 v9=x21 v10=x22 v11=x23 v13=x9 v15=x9 v17=x9 v19=x9 v21=x9 v23=x9 v25=x9 v27=x9 v29=x9 v31=x9
	.cfi_startproc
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
	mov	x11, x2
	mov	x12, x3
	mov	x13, x4
	mov	x14, x5
	mov	x15, x6
	mov	x19, x7
Lk_asm_mix_block0:
	; v8 = asm "sub %0, %1, %2", "=r,r,r"(v1, v0) -> i64
	mov	x1, x10
	mov	x2, x9
	sub x0, x1, x2
	mov	x20, x0
	; v9 = asm "madd %0, %1, %2, %3", "=r,r,r,r"(v2, v3, v8) -> i64
	mov	x1, x11
	mov	x2, x12
	mov	x3, x20
	madd x0, x1, x2, x3
	mov	x21, x0
	; v10 = asm "mov x3, #77\n\tmov x5, #5\n\tmadd %0, %1, x5, x3", "=r,r,~{x3},~{x5}"(v9) -> i64
	mov	x1, x21
	mov x3, #77
	mov x5, #5
	madd x0, x1, x5, x3
	mov	x22, x0
	; v11 = iconst.i64 3
	movz	x23, #0x3
	; v12 = imul v0, v11
	; v13 = iadd v1, v12
	madd	x9, x9, x23, x10
	; v14 = imul v13, v11
	; v15 = iadd v2, v14
	madd	x9, x9, x23, x11
	; v16 = imul v15, v11
	; v17 = iadd v3, v16
	madd	x9, x9, x23, x12
	; v18 = imul v17, v11
	; v19 = iadd v4, v18
	madd	x9, x9, x23, x13
	; v20 = imul v19, v11
	; v21 = iadd v5, v20
	madd	x9, x9, x23, x14
	; v22 = imul v21, v11
	; v23 = iadd v6, v22
	madd	x9, x9, x23, x15
	; v24 = imul v23, v11
	; v25 = iadd v7, v24
	madd	x9, x9, x23, x19
	; v26 = imul v25, v11
	; v27 = iadd v8, v26
	madd	x9, x9, x23, x20
	; v28 = imul v27, v11
	; v29 = iadd v9, v28
	madd	x9, x9, x23, x21
	; v30 = imul v29, v11
	; v31 = iadd v10, v30
	madd	x9, x9, x23, x22
	; return v31
	mov	x0, x9
	ldp	x24, x23, [x29, #-48]
	ldp	x22, x21, [x29, #-32]
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_asm_mix_end:
	.cfi_endproc
	.section	__TEXT,__text
	.globl	_k_asm_pair
	.p2align	2
_k_asm_pair:
Lk_asm_pair_begin:
	; regalloc: v0=x19 v1=x9 v2=x9 v3=x10 v4=x9 v5=x9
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
	mov	x9, x1
Lk_asm_pair_block0:
	; v2, v3 = asm "mov %0, %3\n\tmov %1, %2", "=&r,=&r,r,r"(v0, v1) -> (i64, i64)
	mov	x2, x19
	mov	x3, x9
	mov x0, x3
	mov x1, x2
	mov	x9, x0
	mov	x10, x1
	; v4 = call @mix_may_throw(v2, v3)
	mov	x0, x9
	mov	x1, x10
	bl	_mix_may_throw
	mov	x9, x0
	; v5 = iadd v0, v4
	add	x9, x19, x9
	; return v5
	mov	x0, x9
	ldp	x20, x19, [x29, #-16]
	mov	sp, x29
	ldp	x29, x30, [sp], #16
	ret
Lk_asm_pair_end:
	.cfi_endproc
	.section	__TEXT,__text
	.globl	_k_invoke_mix
	.p2align	2
_k_invoke_mix:
Lk_invoke_mix_begin:
	; regalloc: v0=x9 v1=x10 v2=x11 v3=x9 v4=x19 v5=x20 v7=x21 v8=x9 v9=x10 v10=x9 v11=x11 v12=x22 v13=x9 v14=x23 v15=x24 v16=x25 v17=x26 v18=x27 v19=x9 v20=x9 v22=x9 v23=x20 v25=x9 v33=x9 v34=x19 v35=x9 v36=x21 v37=x9 v38=x9 v39=x10 v41=x11 v43=x11 v45=x11 v47=x11 v49=x11 v51=x10 v53=x9
	.cfi_startproc
	.cfi_personality 155, ___gxx_personality_v0
	.cfi_lsda 16, Lk_invoke_mix_lsda
	stp	x29, x30, [sp, #-16]!
	mov	x29, sp
	.cfi_def_cfa x29, 16
	.cfi_offset x30, -8
	.cfi_offset x29, -16
	stp	x28, x27, [sp, #-80]!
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
	.cfi_offset x27, -88
	.cfi_offset x28, -96
	mov	x9, x0
	mov	x10, x1
Lk_invoke_mix_block0:
	; v2 = iconst.i64 0
	movz	x11, #0x0
	; jump block1(v0, v1, v2)
	mov	x19, x10
	mov	x20, x11
Lk_invoke_mix_block1:
	; v6 = iconst.i64 8
	; v7 = load.i64 v3
	ldr	x21, [x9]
	; v8 = ptradd v3, v6
	add	x9, x9, #8
	; v9 = load.i64 v8
	ldr	x10, [x9]
	; v10 = ptradd v8, v6
	add	x9, x9, #8
	; v11 = load.i64 v10
	ldr	x11, [x9]
	; v12 = ptradd v10, v6
	add	x22, x9, #8
	; v13 = load.i64 v12
	ldr	x9, [x22]
	; v14 = iadd v7, v9
	add	x23, x21, x10
	; v15 = isub v9, v11
	sub	x24, x10, x11
	; v16 = imul v11, v13
	mul	x25, x11, x9
	; v17 = xor v7, v13
	eor	x26, x21, x9
	; v18 = iadd v14, v16
	add	x27, x23, x25
	; v19 = isub v15, v17
	sub	x9, x24, x26
	; v20 = invoke @mix_may_throw(v18, v19), block2, block4
	mov	x0, x27
	mov	x1, x9
Lk_invoke_mix_inst16_begin:
	bl	_mix_may_throw
Lk_invoke_mix_inst16_end:
	mov	x9, x0
Lk_invoke_mix_block2:
	; v54 = iconst.i64 3
	; v21 = shl v5, v54
	; v22 = iadd v20, v21
	add	x9, x9, x20, lsl #3
	; v23 = xor v7, v22
	eor	x20, x21, x9
	; v24 = iconst.i64 1
	; v25 = isub v4, v24
	sub	x9, x19, #1
	; v26 = icmp.ne v4, v24
	; brif v26, block1(v12, v25, v23), block3
	cmp	x19, #1
	b.eq	Lk_invoke_mix_block3
	mov	x19, x9
	mov	x9, x22
	b	Lk_invoke_mix_block1
Lk_invoke_mix_block3:
	; return v23
	mov	x0, x20
	ldp	x28, x27, [sp, #0]
	ldp	x26, x25, [sp, #16]
	ldp	x24, x23, [sp, #32]
	ldp	x22, x21, [sp, #48]
	ldp	x20, x19, [sp, #64]
	add	sp, sp, #80
	ldp	x29, x30, [sp], #16
	ret
Lk_invoke_mix_block4:
	; v33, v34 = landingpad catch @_ZTIl, catch null
	mov	x9, x0
	mov	x19, x1
	; v35 = call @__cxa_begin_catch(v33)
	mov	x0, x9
	bl	___cxa_begin_catch
	mov	x9, x0
	; v36 = load.i64 v35
	ldr	x21, [x9]
	; call @__cxa_end_catch()
	bl	___cxa_end_catch
	; v37 = eh_typeid @_ZTIl
	movz	w9, #0x1
	; v38 = icmp.eq v34, v37
	cmp	w19, w9
	cset	w9, eq
	; v39 = iconst.i64 3
	movz	x10, #0x3
	; v40 = imul v14, v39
	; v41 = iadd v15, v40
	madd	x11, x23, x10, x24
	; v42 = imul v41, v39
	; v43 = iadd v16, v42
	madd	x11, x11, x10, x25
	; v44 = imul v43, v39
	; v45 = iadd v17, v44
	madd	x11, x11, x10, x26
	; v46 = imul v45, v39
	; v47 = iadd v18, v46
	madd	x11, x11, x10, x27
	; v48 = imul v47, v39
	; v49 = iadd v5, v48
	madd	x11, x11, x10, x20
	; v50 = imul v49, v39
	; v51 = iadd v36, v50
	madd	x10, x11, x10, x21
	; v52 = iconst.i64 -1
	; v53 = select v38, v51, v52
	tst	w9, #255
	csinv	x9, x10, xzr, ne
	; return v53
	mov	x0, x9
	ldp	x28, x27, [sp, #0]
	ldp	x26, x25, [sp, #16]
	ldp	x24, x23, [sp, #32]
	ldp	x22, x21, [sp, #48]
	ldp	x20, x19, [sp, #64]
	add	sp, sp, #80
	ldp	x29, x30, [sp], #16
	ret
Lk_invoke_mix_end:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2
GCC_except_table_k_invoke_mix:
Lk_invoke_mix_lsda:
	.byte	255
	.byte	155
	.uleb128	Lk_invoke_mix_ttbase-Lk_invoke_mix_ttref
Lk_invoke_mix_ttref:
	.byte	1
	.uleb128	Lk_invoke_mix_cst_end-Lk_invoke_mix_cst_begin
Lk_invoke_mix_cst_begin:
	.uleb128	Lk_invoke_mix_begin-Lk_invoke_mix_begin
	.uleb128	Lk_invoke_mix_inst16_begin-Lk_invoke_mix_begin
	.byte	0, 0
	.uleb128	Lk_invoke_mix_inst16_begin-Lk_invoke_mix_begin
	.uleb128	Lk_invoke_mix_inst16_end-Lk_invoke_mix_inst16_begin
	.uleb128	Lk_invoke_mix_block4-Lk_invoke_mix_begin
	.uleb128	1
	.uleb128	Lk_invoke_mix_inst16_end-Lk_invoke_mix_begin
	.uleb128	Lk_invoke_mix_end-Lk_invoke_mix_inst16_end
	.byte	0, 0
Lk_invoke_mix_cst_end:
	.byte	1, 1, 2, 0
	.p2align	2
	.long	0
Lk_invoke_mix_tt0:
	.long	__ZTIl@GOT-Lk_invoke_mix_tt0
Lk_invoke_mix_ttbase:
	.section	__TEXT,__text
	.subsections_via_symbols
