	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_private_acc
	.p2align	2
_private_acc:
Lprivate_acc_begin:
	; regalloc: v0=x9 v1=x10 v3=x11 v5=x12 v16=x15 v21=x10 v26=x9 v30=x10 v31=x9 v36=x11 v39=x14 v45=x13 v47=x12 v55=x11 v62=x14 v63=x12 v64=x11 v65=x13 v66=x14 v68=x12 v69=x11 v70=x9
	.cfi_startproc
	.cfi_def_cfa_offset 0
	mov	x9, x0
	mov	x10, x1
Lprivate_acc_block0:
	; v3 = iconst.i32 0
	movz	w11, #0x0
	; v5 = iconst.i64 0
	movz	x12, #0x0
	; v12 = icmp.ugt v1, v5
	; brif v12, block2(v5, v5, v3, v5), block3(v5, v3, v5)
	cmp	x10, #0
	b.hi	Lprivate_acc_inst14_else
	mov	x9, x12
	b	Lprivate_acc_block3
Lprivate_acc_inst14_else:
	mov	x13, x11
	mov	x11, x12
	mov	x14, x12
Lprivate_acc_block2:
	; v13 = iconst.i64 3
	; v14 = shl v63, v13
	; v15 = ptradd v0, v14
	; v16 = load.i64 v15
	ldr	x15, [x9, x12, lsl #3]
	; v51 = iconst.i64 0
	; v18 = icmp.slt v16, v51
	; brif v18, block5, block4
	tbnz	x15, #63, Lprivate_acc_block5
Lprivate_acc_block4:
	; v36 = iadd v16, v64
	add	x11, x15, x11
	; jump block6(v36, v66)
	b	Lprivate_acc_block6
Lprivate_acc_block5:
	; v39 = iadd v16, v66
	add	x14, x15, x14
	; jump block6(v64, v39)
Lprivate_acc_block6:
	; v44 = iconst.i32 1
	; v45 = iadd v65, v44
	add	w13, w13, #1
	; v46 = iconst.i64 1
	; v47 = iadd v63, v46
	add	x12, x12, #1
	; v71 = icmp.ugt v1, v47
	; brif v71, block2(v47, v55, v45, v62), block3(v55, v45, v62)
	cmp	x10, x12
	b.hi	Lprivate_acc_block2
	mov	x12, x11
	mov	x11, x13
	mov	x9, x14
Lprivate_acc_block3:
	; v21 = iconst.i64 3
	movz	x10, #0x3
	; v22 = imul v70, v21
	; v26 = iadd v22, v68
	madd	x9, x9, x10, x12
	; v30 = uext.i64 v69
	mov	w10, w11
	; v31 = iadd v26, v30
	add	x9, x9, x10
	; return v31
	mov	x0, x9
	ret
Lprivate_acc_end:
	.cfi_endproc
	.subsections_via_symbols
