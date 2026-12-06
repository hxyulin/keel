	.intel_syntax noprefix
	.section	".text","ax",@progbits
	.globl "known_bits"
	.p2align	4
	.type	"known_bits",@function
"known_bits":
.Lknown_bits_begin:
	.cfi_startproc
	.cfi_def_cfa 7, 8
	mov	esi, edi
.Lknown_bits_block0:
	# v1 = trunc.i8 v0
	# v2 = uext.i64 v1
	movzx	eax, sil
	# return v2
	ret
.Lknown_bits_end:
	.cfi_endproc
	.size "known_bits", .-"known_bits"
	.section	".text","ax",@progbits
	.globl "known_add"
	.p2align	4
	.type	"known_add",@function
"known_add":
.Lknown_add_begin:
	.cfi_startproc
	.cfi_def_cfa 7, 8
	mov	rsi, rdi
.Lknown_add_block0:
	# v1 = iconst.i64 15
	# v2 = and v0, v1
	and	rsi, 15
	# v3 = uext.i128 v2
	# v4 = iconst.i128 16
	# v5 = iadd v3, v4
	mov	rax, rsi
	add	rax, 16
	mov	rdx, 0
	adc	rdx, rdx
	# v8 = trunc.i64 v5
	# return v8
	ret
.Lknown_add_end:
	.cfi_endproc
	.size "known_add", .-"known_add"
	.section	".note.GNU-stack","",@progbits
