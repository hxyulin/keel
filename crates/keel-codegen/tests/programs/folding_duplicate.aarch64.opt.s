	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_folding_duplicate
	.p2align	2
_folding_duplicate:
Lfolding_duplicate_begin:
	; regalloc: v1=x9
	.cfi_startproc
	.cfi_def_cfa_offset 0
Lfolding_duplicate_block0:
	; v1 = iconst.i64 14
	movz	x9, #0xe
	; return v1
	mov	x0, x9
	ret
Lfolding_duplicate_end:
	.cfi_endproc
	.subsections_via_symbols
