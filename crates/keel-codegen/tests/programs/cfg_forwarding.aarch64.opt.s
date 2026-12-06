	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_forward
	.p2align	2
_forward:
Lforward_begin:
	; regalloc: v0=x9 v1=x10 v2=x11 v10=x9 v11=x10
	.cfi_startproc
	.cfi_def_cfa_offset 0
	mov	x9, x0
	mov	x10, x1
	mov	x11, x2
Lforward_block0:
	; v11 = select v2, v1, v0
	tst	w11, #255
	csel	x10, x10, x9, ne
	; v9 = imul v11, v11
	; v10 = iadd v0, v9
	madd	x9, x10, x10, x9
	; return v10
	mov	x0, x9
	ret
Lforward_end:
	.cfi_endproc
	.subsections_via_symbols
