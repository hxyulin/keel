	.section	__TEXT,__text
	.section	__TEXT,__text
	.globl	_main
	.p2align	2
_main:
Lmain_begin:
	; regalloc:
	.cfi_startproc
	.cfi_def_cfa_offset 0
Lmain_block0:
	; trap
	brk	#1
Lmain_end:
	.cfi_endproc
	.subsections_via_symbols
