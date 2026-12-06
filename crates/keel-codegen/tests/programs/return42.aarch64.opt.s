	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_main
	.p2align	2
_main:
Lmain_begin:
	; regalloc: v0=x9
	.cfi_startproc
	.cfi_def_cfa_offset 0
Lmain_block0:
	; v0 = iconst.i32 42
	movz	w9, #0x2a
	; return v0
	mov	x0, x9
	ret
Lmain_end:
	.cfi_endproc
	.subsections_via_symbols
