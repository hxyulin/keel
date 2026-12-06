	.intel_syntax noprefix
	.section	".text","ax",@progbits
	.globl "main"
	.p2align	4
	.type	"main",@function
"main":
.Lmain_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
.Lmain_block0:
	# v0 = iconst.i128 1
	mov	eax, 1
	xor	edx, edx
	# v1 = iconst.i32 127
	# v2 = shl v0, v1
	mov	edx, eax
	xor	eax, eax
	shl	rdx, 63
	mov	esi, eax
	mov	rdi, rdx
	# v3 = iconst.i128 -1
	lea	rax, [rax + -1]
	mov	rdx, rax
	mov	r8, rax
	mov	r9, rdx
	# v4 = sdiv v2, v3
	or	rax, r9
	je	".Lmain_trap"
	mov	rax, r8
	and	rax, r9
	cmp	rax, -1
	jne	".Lmain_inst4_divok"
	mov	rax, rsi
	test	rax, rax
	jne	".Lmain_inst4_divok"
	movabs	rax, 9223372036854775808
	cmp	rax, rdi
	je	".Lmain_trap"
.Lmain_inst4_divok:
	mov	rdx, r8
	mov	rcx, r9
	mov	r11, rdi
	mov	rdi, rsi
	mov	rsi, r11
	call	"__divti3"@PLT
	# v5 = trunc.i32 v4
	# return v5
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
	.cfi_def_cfa 6, 16
.Lmain_trap:
	ud2
.Lmain_end:
	.cfi_endproc
	.size "main", .-"main"
	.section	".note.GNU-stack","",@progbits
