	.intel_syntax noprefix
	.section	".text","ax",@progbits
	.globl "main"
	.p2align	4
	.type	"main",@function
"main":
.Lmain_begin:
	.cfi_startproc
	.cfi_def_cfa 7, 8
.Lmain_block0:
	# v0 = iconst.i32 42
	mov	esi, 42
	# return v0
	mov	rax, rsi
	ret
.Lmain_end:
	.cfi_endproc
	.size "main", .-"main"
	.section	".note.GNU-stack","",@progbits
