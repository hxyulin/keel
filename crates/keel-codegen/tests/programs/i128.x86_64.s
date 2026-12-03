	.intel_syntax noprefix
	.section	".text","ax",@progbits
	.globl "k_iadd"
	.p2align	4
	.type	"k_iadd",@function
"k_iadd":
.Lk_iadd_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_iadd_block0:
	# v2 = iadd v0, v1
	add	rsi, r8
	adc	rdi, r9
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_iadd_end:
	.cfi_endproc
	.size "k_iadd", .-"k_iadd"
	.section	".text","ax",@progbits
	.globl "k_isub"
	.p2align	4
	.type	"k_isub",@function
"k_isub":
.Lk_isub_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_isub_block0:
	# v2 = isub v0, v1
	sub	rsi, r8
	sbb	rdi, r9
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_isub_end:
	.cfi_endproc
	.size "k_isub", .-"k_isub"
	.section	".text","ax",@progbits
	.globl "k_imul"
	.p2align	4
	.type	"k_imul",@function
"k_imul":
.Lk_imul_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_imul_block0:
	# v2 = imul v0, v1
	mov	rax, rsi
	mul	r8
	mov	rcx, rsi
	imul	rcx, r9
	add	rdx, rcx
	mov	rcx, rdi
	imul	rcx, r8
	add	rdx, rcx
	mov	rsi, rax
	mov	rdi, rdx
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_imul_end:
	.cfi_endproc
	.size "k_imul", .-"k_imul"
	.section	".text","ax",@progbits
	.globl "k_udiv"
	.p2align	4
	.type	"k_udiv",@function
"k_udiv":
.Lk_udiv_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_udiv_block0:
	# v2 = udiv v0, v1
	mov	rax, r8
	or	rax, r9
	je	".Lk_udiv_trap"
	mov	rdx, r8
	mov	rcx, r9
	mov	r11, rdi
	mov	rdi, rsi
	mov	rsi, r11
	call	"__udivti3"@PLT
	mov	rsi, rax
	mov	rdi, rdx
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
	.cfi_def_cfa 6, 16
.Lk_udiv_trap:
	ud2
.Lk_udiv_end:
	.cfi_endproc
	.size "k_udiv", .-"k_udiv"
	.section	".text","ax",@progbits
	.globl "k_sdiv"
	.p2align	4
	.type	"k_sdiv",@function
"k_sdiv":
.Lk_sdiv_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_sdiv_block0:
	# v2 = sdiv v0, v1
	mov	rax, r8
	or	rax, r9
	je	".Lk_sdiv_trap"
	mov	rax, r8
	and	rax, r9
	cmp	rax, -1
	jne	".Lk_sdiv_inst0_divok"
	mov	rax, rsi
	test	rax, rax
	jne	".Lk_sdiv_inst0_divok"
	movabs	rax, 9223372036854775808
	cmp	rax, rdi
	je	".Lk_sdiv_trap"
.Lk_sdiv_inst0_divok:
	mov	rdx, r8
	mov	rcx, r9
	mov	r11, rdi
	mov	rdi, rsi
	mov	rsi, r11
	call	"__divti3"@PLT
	mov	rsi, rax
	mov	rdi, rdx
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
	.cfi_def_cfa 6, 16
.Lk_sdiv_trap:
	ud2
.Lk_sdiv_end:
	.cfi_endproc
	.size "k_sdiv", .-"k_sdiv"
	.section	".text","ax",@progbits
	.globl "k_urem"
	.p2align	4
	.type	"k_urem",@function
"k_urem":
.Lk_urem_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_urem_block0:
	# v2 = urem v0, v1
	mov	rax, r8
	or	rax, r9
	je	".Lk_urem_trap"
	mov	rdx, r8
	mov	rcx, r9
	mov	r11, rdi
	mov	rdi, rsi
	mov	rsi, r11
	call	"__umodti3"@PLT
	mov	rsi, rax
	mov	rdi, rdx
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
	.cfi_def_cfa 6, 16
.Lk_urem_trap:
	ud2
.Lk_urem_end:
	.cfi_endproc
	.size "k_urem", .-"k_urem"
	.section	".text","ax",@progbits
	.globl "k_srem"
	.p2align	4
	.type	"k_srem",@function
"k_srem":
.Lk_srem_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_srem_block0:
	# v2 = srem v0, v1
	mov	rax, r8
	or	rax, r9
	je	".Lk_srem_trap"
	mov	rdx, r8
	mov	rcx, r9
	mov	r11, rdi
	mov	rdi, rsi
	mov	rsi, r11
	call	"__modti3"@PLT
	mov	rsi, rax
	mov	rdi, rdx
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
	.cfi_def_cfa 6, 16
.Lk_srem_trap:
	ud2
.Lk_srem_end:
	.cfi_endproc
	.size "k_srem", .-"k_srem"
	.section	".text","ax",@progbits
	.globl "k_and"
	.p2align	4
	.type	"k_and",@function
"k_and":
.Lk_and_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_and_block0:
	# v2 = and v0, v1
	and	rsi, r8
	and	rdi, r9
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_and_end:
	.cfi_endproc
	.size "k_and", .-"k_and"
	.section	".text","ax",@progbits
	.globl "k_or"
	.p2align	4
	.type	"k_or",@function
"k_or":
.Lk_or_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_or_block0:
	# v2 = or v0, v1
	or	rsi, r8
	or	rdi, r9
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_or_end:
	.cfi_endproc
	.size "k_or", .-"k_or"
	.section	".text","ax",@progbits
	.globl "k_xor"
	.p2align	4
	.type	"k_xor",@function
"k_xor":
.Lk_xor_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_xor_block0:
	# v2 = xor v0, v1
	xor	rsi, r8
	xor	rdi, r9
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_xor_end:
	.cfi_endproc
	.size "k_xor", .-"k_xor"
	.section	".text","ax",@progbits
	.globl "k_shl"
	.p2align	4
	.type	"k_shl",@function
"k_shl":
.Lk_shl_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_shl_block0:
	# v2 = shl v0, v1
	mov	rcx, r8
	mov	rax, rsi
	mov	rdx, rdi
	shld	rdx, rax, cl
	shl	rax, cl
	test	cl, 64
	je	".Lk_shl_inst0_shifted"
	mov	rdx, rax
	xor	eax, eax
.Lk_shl_inst0_shifted:
	mov	rsi, rax
	mov	rdi, rdx
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_shl_end:
	.cfi_endproc
	.size "k_shl", .-"k_shl"
	.section	".text","ax",@progbits
	.globl "k_ushr"
	.p2align	4
	.type	"k_ushr",@function
"k_ushr":
.Lk_ushr_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_ushr_block0:
	# v2 = ushr v0, v1
	mov	rcx, r8
	mov	rax, rsi
	mov	rdx, rdi
	shrd	rax, rdx, cl
	shr	rdx, cl
	test	cl, 64
	je	".Lk_ushr_inst0_shifted"
	mov	rax, rdx
	xor	edx, edx
.Lk_ushr_inst0_shifted:
	mov	rsi, rax
	mov	rdi, rdx
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_ushr_end:
	.cfi_endproc
	.size "k_ushr", .-"k_ushr"
	.section	".text","ax",@progbits
	.globl "k_sshr"
	.p2align	4
	.type	"k_sshr",@function
"k_sshr":
.Lk_sshr_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_sshr_block0:
	# v2 = sshr v0, v1
	mov	rcx, r8
	mov	rax, rsi
	mov	rdx, rdi
	shrd	rax, rdx, cl
	sar	rdx, cl
	test	cl, 64
	je	".Lk_sshr_inst0_shifted"
	mov	rax, rdx
	sar	rdx, 63
.Lk_sshr_inst0_shifted:
	mov	rsi, rax
	mov	rdi, rdx
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_sshr_end:
	.cfi_endproc
	.size "k_sshr", .-"k_sshr"
	.section	".text","ax",@progbits
	.globl "k_rotl"
	.p2align	4
	.type	"k_rotl",@function
"k_rotl":
.Lk_rotl_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_rotl_block0:
	# v2 = rotl v0, v1
	mov	rcx, r8
	mov	rax, rsi
	mov	rdx, rdi
	test	cl, 64
	je	".Lk_rotl_inst0_swapped"
	xchg	rax, rdx
.Lk_rotl_inst0_swapped:
	mov	r11, rax
	shld	rax, rdx, cl
	shld	rdx, r11, cl
	mov	rsi, rax
	mov	rdi, rdx
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_rotl_end:
	.cfi_endproc
	.size "k_rotl", .-"k_rotl"
	.section	".text","ax",@progbits
	.globl "k_rotr"
	.p2align	4
	.type	"k_rotr",@function
"k_rotr":
.Lk_rotr_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_rotr_block0:
	# v2 = rotr v0, v1
	mov	rcx, r8
	mov	rax, rsi
	mov	rdx, rdi
	test	cl, 64
	je	".Lk_rotr_inst0_swapped"
	xchg	rax, rdx
.Lk_rotr_inst0_swapped:
	mov	r11, rax
	shrd	rax, rdx, cl
	shrd	rdx, r11, cl
	mov	rsi, rax
	mov	rdi, rdx
	# return v2
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_rotr_end:
	.cfi_endproc
	.size "k_rotr", .-"k_rotr"
	.section	".text","ax",@progbits
	.globl "k_ineg"
	.p2align	4
	.type	"k_ineg",@function
"k_ineg":
.Lk_ineg_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_ineg_block0:
	# v1 = ineg v0
	mov	rax, rsi
	mov	rdx, rdi
	neg	rax
	adc	rdx, 0
	neg	rdx
	mov	rsi, rax
	mov	rdi, rdx
	# return v1
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_ineg_end:
	.cfi_endproc
	.size "k_ineg", .-"k_ineg"
	.section	".text","ax",@progbits
	.globl "k_bnot"
	.p2align	4
	.type	"k_bnot",@function
"k_bnot":
.Lk_bnot_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_bnot_block0:
	# v1 = bnot v0
	mov	rax, rsi
	mov	rdx, rdi
	not	rax
	not	rdx
	mov	rsi, rax
	mov	rdi, rdx
	# return v1
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_bnot_end:
	.cfi_endproc
	.size "k_bnot", .-"k_bnot"
	.section	".text","ax",@progbits
	.globl "k_clz"
	.p2align	4
	.type	"k_clz",@function
"k_clz":
.Lk_clz_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_clz_block0:
	# v1 = clz v0
	mov	rdx, rdi
	test	rdx, rdx
	je	".Lk_clz_inst0_low"
	bsr	rax, rdx
	xor	eax, 63
	jmp	".Lk_clz_inst0_counted"
.Lk_clz_inst0_low:
	mov	rdx, rsi
	bsr	rax, rdx
	mov	ecx, 127
	cmove	eax, ecx
	xor	eax, 63
	add	eax, 64
.Lk_clz_inst0_counted:
	xor	edx, edx
	mov	rsi, rax
	mov	rdi, rdx
	# return v1
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_clz_end:
	.cfi_endproc
	.size "k_clz", .-"k_clz"
	.section	".text","ax",@progbits
	.globl "k_ctz"
	.p2align	4
	.type	"k_ctz",@function
"k_ctz":
.Lk_ctz_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_ctz_block0:
	# v1 = ctz v0
	mov	rdx, rsi
	test	rdx, rdx
	je	".Lk_ctz_inst0_high"
	bsf	rax, rdx
	jmp	".Lk_ctz_inst0_counted"
.Lk_ctz_inst0_high:
	mov	rdx, rdi
	bsf	rax, rdx
	mov	ecx, 64
	cmove	eax, ecx
	add	eax, 64
.Lk_ctz_inst0_counted:
	xor	edx, edx
	mov	rsi, rax
	mov	rdi, rdx
	# return v1
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_ctz_end:
	.cfi_endproc
	.size "k_ctz", .-"k_ctz"
	.section	".text","ax",@progbits
	.globl "k_popcnt"
	.p2align	4
	.type	"k_popcnt",@function
"k_popcnt":
.Lk_popcnt_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_popcnt_block0:
	# v1 = popcnt v0
	movq	xmm14, rdi
	mov	rax, rsi
	mov	rcx, rax
	shr	rcx, 1
	movabs	rdx, 6148914691236517205
	and	rcx, rdx
	sub	rax, rcx
	mov	rcx, rax
	shr	rcx, 2
	movabs	rdx, 3689348814741910323
	and	rax, rdx
	and	rcx, rdx
	add	rax, rcx
	mov	rcx, rax
	shr	rcx, 4
	add	rax, rcx
	movabs	rdx, 1085102592571150095
	and	rax, rdx
	mov	rcx, rax
	shr	rcx, 8
	add	rax, rcx
	mov	rcx, rax
	shr	rcx, 16
	add	rax, rcx
	mov	rcx, rax
	shr	rcx, 32
	add	rax, rcx
	and	eax, 127
	movq	xmm15, rax
	movq	rax, xmm14
	mov	rcx, rax
	shr	rcx, 1
	movabs	rdx, 6148914691236517205
	and	rcx, rdx
	sub	rax, rcx
	mov	rcx, rax
	shr	rcx, 2
	movabs	rdx, 3689348814741910323
	and	rax, rdx
	and	rcx, rdx
	add	rax, rcx
	mov	rcx, rax
	shr	rcx, 4
	add	rax, rcx
	movabs	rdx, 1085102592571150095
	and	rax, rdx
	mov	rcx, rax
	shr	rcx, 8
	add	rax, rcx
	mov	rcx, rax
	shr	rcx, 16
	add	rax, rcx
	mov	rcx, rax
	shr	rcx, 32
	add	rax, rcx
	and	eax, 127
	movq	rcx, xmm15
	add	rax, rcx
	xor	edx, edx
	mov	rsi, rax
	mov	rdi, rdx
	# return v1
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_popcnt_end:
	.cfi_endproc
	.size "k_popcnt", .-"k_popcnt"
	.section	".text","ax",@progbits
	.globl "k_bswap"
	.p2align	4
	.type	"k_bswap",@function
"k_bswap":
.Lk_bswap_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_bswap_block0:
	# v1 = bswap v0
	mov	rax, rdi
	mov	rdx, rsi
	bswap	rax
	bswap	rdx
	mov	rsi, rax
	mov	rdi, rdx
	# return v1
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_bswap_end:
	.cfi_endproc
	.size "k_bswap", .-"k_bswap"
	.section	".text","ax",@progbits
	.globl "k_eq"
	.p2align	4
	.type	"k_eq",@function
"k_eq":
.Lk_eq_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_eq_block0:
	# v2 = icmp.eq v0, v1
	mov	rax, rsi
	xor	rax, r8
	mov	rdx, rdi
	xor	rdx, r9
	or	rax, rdx
	sete	sil
	# v3 = uext.i32 v2
	movzx	esi, sil
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_eq_end:
	.cfi_endproc
	.size "k_eq", .-"k_eq"
	.section	".text","ax",@progbits
	.globl "k_ne"
	.p2align	4
	.type	"k_ne",@function
"k_ne":
.Lk_ne_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_ne_block0:
	# v2 = icmp.ne v0, v1
	mov	rax, rsi
	xor	rax, r8
	mov	rdx, rdi
	xor	rdx, r9
	or	rax, rdx
	setne	sil
	# v3 = uext.i32 v2
	movzx	esi, sil
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_ne_end:
	.cfi_endproc
	.size "k_ne", .-"k_ne"
	.section	".text","ax",@progbits
	.globl "k_slt"
	.p2align	4
	.type	"k_slt",@function
"k_slt":
.Lk_slt_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_slt_block0:
	# v2 = icmp.slt v0, v1
	mov	rax, rsi
	cmp	rax, r8
	mov	rdx, rdi
	sbb	rdx, r9
	setl	sil
	# v3 = uext.i32 v2
	movzx	esi, sil
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_slt_end:
	.cfi_endproc
	.size "k_slt", .-"k_slt"
	.section	".text","ax",@progbits
	.globl "k_sle"
	.p2align	4
	.type	"k_sle",@function
"k_sle":
.Lk_sle_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_sle_block0:
	# v2 = icmp.sle v0, v1
	mov	rax, r8
	cmp	rax, rsi
	mov	rdx, r9
	sbb	rdx, rdi
	setge	sil
	# v3 = uext.i32 v2
	movzx	esi, sil
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_sle_end:
	.cfi_endproc
	.size "k_sle", .-"k_sle"
	.section	".text","ax",@progbits
	.globl "k_sgt"
	.p2align	4
	.type	"k_sgt",@function
"k_sgt":
.Lk_sgt_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_sgt_block0:
	# v2 = icmp.sgt v0, v1
	mov	rax, r8
	cmp	rax, rsi
	mov	rdx, r9
	sbb	rdx, rdi
	setl	sil
	# v3 = uext.i32 v2
	movzx	esi, sil
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_sgt_end:
	.cfi_endproc
	.size "k_sgt", .-"k_sgt"
	.section	".text","ax",@progbits
	.globl "k_sge"
	.p2align	4
	.type	"k_sge",@function
"k_sge":
.Lk_sge_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_sge_block0:
	# v2 = icmp.sge v0, v1
	mov	rax, rsi
	cmp	rax, r8
	mov	rdx, rdi
	sbb	rdx, r9
	setge	sil
	# v3 = uext.i32 v2
	movzx	esi, sil
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_sge_end:
	.cfi_endproc
	.size "k_sge", .-"k_sge"
	.section	".text","ax",@progbits
	.globl "k_ult"
	.p2align	4
	.type	"k_ult",@function
"k_ult":
.Lk_ult_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_ult_block0:
	# v2 = icmp.ult v0, v1
	mov	rax, rsi
	cmp	rax, r8
	mov	rdx, rdi
	sbb	rdx, r9
	setb	sil
	# v3 = uext.i32 v2
	movzx	esi, sil
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_ult_end:
	.cfi_endproc
	.size "k_ult", .-"k_ult"
	.section	".text","ax",@progbits
	.globl "k_ule"
	.p2align	4
	.type	"k_ule",@function
"k_ule":
.Lk_ule_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_ule_block0:
	# v2 = icmp.ule v0, v1
	mov	rax, r8
	cmp	rax, rsi
	mov	rdx, r9
	sbb	rdx, rdi
	setae	sil
	# v3 = uext.i32 v2
	movzx	esi, sil
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_ule_end:
	.cfi_endproc
	.size "k_ule", .-"k_ule"
	.section	".text","ax",@progbits
	.globl "k_ugt"
	.p2align	4
	.type	"k_ugt",@function
"k_ugt":
.Lk_ugt_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_ugt_block0:
	# v2 = icmp.ugt v0, v1
	mov	rax, r8
	cmp	rax, rsi
	mov	rdx, r9
	sbb	rdx, rdi
	setb	sil
	# v3 = uext.i32 v2
	movzx	esi, sil
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_ugt_end:
	.cfi_endproc
	.size "k_ugt", .-"k_ugt"
	.section	".text","ax",@progbits
	.globl "k_uge"
	.p2align	4
	.type	"k_uge",@function
"k_uge":
.Lk_uge_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_uge_block0:
	# v2 = icmp.uge v0, v1
	mov	rax, rsi
	cmp	rax, r8
	mov	rdx, rdi
	sbb	rdx, r9
	setae	sil
	# v3 = uext.i32 v2
	movzx	esi, sil
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_uge_end:
	.cfi_endproc
	.size "k_uge", .-"k_uge"
	.section	".text","ax",@progbits
	.globl "k_select"
	.p2align	4
	.type	"k_select",@function
"k_select":
.Lk_select_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	push	r12
	.cfi_offset 12, -32
	mov	rbx, r8
	mov	r8, rdx
	mov	r12, r9
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_select_block0:
	# v3 = select v0, v1, v2
	mov	rax, rsi
	or	rax, rdi
	mov	rax, rbx
	cmovne	rax, r8
	mov	rdx, r12
	cmovne	rdx, r9
	mov	rsi, rax
	mov	rdi, rdx
	# return v3
	mov	rax, rsi
	mov	rdx, rdi
	lea	rsp, [rbp + -16]
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_select_end:
	.cfi_endproc
	.size "k_select", .-"k_select"
	.section	".text","ax",@progbits
	.globl "k_select32"
	.p2align	4
	.type	"k_select32",@function
"k_select32":
.Lk_select32_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	sub	rsp, 8
	mov	r9, rcx
	mov	rbx, r8
	mov	r8, rdx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_select32_block0:
	# v3 = select v0, v1, v2
	test	esi, esi
	mov	rax, r9
	cmovne	rax, rdi
	mov	rdx, rbx
	cmovne	rdx, r8
	mov	rsi, rax
	mov	rdi, rdx
	# return v3
	mov	rax, rsi
	mov	rdx, rdi
	lea	rsp, [rbp + -8]
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_select32_end:
	.cfi_endproc
	.size "k_select32", .-"k_select32"
	.section	".text","ax",@progbits
	.globl "k_truth"
	.p2align	4
	.type	"k_truth",@function
"k_truth":
.Lk_truth_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_truth_block0:
	# v1 = iconst.i64 1
	mov	r8d, 1
	# v2 = iconst.i64 0
	xor	r9d, r9d
	# v3 = select v0, v1, v2
	mov	rax, rsi
	or	rax, rdi
	mov	rax, r9
	cmovne	rax, r8
	mov	r8, rax
	# brif v0, block1, block2
	mov	rax, rsi
	or	rax, rdi
	jne	".Lk_truth_block1"
.Lk_truth_block2:
	# v6 = iconst.i64 4
	# v7 = iadd v3, v6
	lea	rsi, [r8 + 4]
	# return v7
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
	.cfi_def_cfa 6, 16
.Lk_truth_block1:
	# v4 = iconst.i64 2
	# v5 = iadd v3, v4
	lea	rsi, [r8 + 2]
	# return v5
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_truth_end:
	.cfi_endproc
	.size "k_truth", .-"k_truth"
	.section	".text","ax",@progbits
	.globl "k_ext"
	.p2align	4
	.type	"k_ext",@function
"k_ext":
.Lk_ext_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	push	r12
	.cfi_offset 12, -32
	push	r13
	.cfi_offset 13, -40
	push	r14
	.cfi_offset 14, -48
	push	r15
	.cfi_offset 15, -56
	sub	rsp, 24
	mov	rsi, rdi
.Lk_ext_block0:
	# v1 = trunc.i32 v0
	mov	rdi, rsi
	# v2 = trunc.i8 v0
	mov	r8, rsi
	# v3 = sext.i128 v0
	mov	rax, rsi
	mov	rdx, rax
	sar	rdx, 63
	mov	qword ptr [rbp + -64], rax
	mov	qword ptr [rbp + -56], rdx
	# v4 = uext.i128 v0
	# v5 = sext.i128 v1
	# v6 = uext.i128 v1
	# v7 = sext.i128 v2
	# v8 = uext.i128 v2
	# v9 = iconst.i128 3
	# v10 = iconst.i128 5
	# v11 = iconst.i128 7
	# v12 = iconst.i128 11
	# v13 = iconst.i128 13
	# v14 = imul v4, v9
	mov	ecx, 3
	mov	rax, rsi
	mul	rcx
	mov	rsi, rax
	mov	r12, rdx
	# v15 = imul v5, v10
	mov	ecx, 5
	movsxd	rax, edi
	imul	rcx
	mov	r13, rax
	mov	r14, rdx
	# v16 = imul v6, v11
	mov	ecx, 7
	mov	eax, edi
	mul	rcx
	mov	rdi, rax
	mov	r15, rdx
	# v17 = imul v7, v12
	mov	ecx, 11
	movsx	rax, r8b
	imul	rcx
	mov	rbx, rax
	mov	r9, rdx
	# v18 = imul v8, v13
	mov	ecx, 13
	movzx	eax, r8b
	mul	rcx
	mov	r8, rax
	mov	qword ptr [rbp + -48], rdx
	# v19 = iadd v3, v14
	mov	rax, qword ptr [rbp + -64]
	add	rax, rsi
	mov	rdx, qword ptr [rbp + -56]
	adc	rdx, r12
	mov	rsi, rax
	mov	r12, rdx
	# v20 = iadd v19, v15
	add	rsi, r13
	adc	r12, r14
	# v21 = iadd v20, v16
	mov	rax, rsi
	add	rax, rdi
	mov	rdx, r12
	adc	rdx, r15
	mov	rsi, rax
	mov	rdi, rdx
	# v22 = iadd v21, v17
	add	rsi, rbx
	adc	rdi, r9
	# v23 = iadd v22, v18
	add	rsi, r8
	adc	rdi, qword ptr [rbp + -48]
	# return v23
	mov	rax, rsi
	mov	rdx, rdi
	lea	rsp, [rbp + -40]
	pop	r15
	pop	r14
	pop	r13
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_ext_end:
	.cfi_endproc
	.size "k_ext", .-"k_ext"
	.section	".text","ax",@progbits
	.globl "k_lo"
	.p2align	4
	.type	"k_lo",@function
"k_lo":
.Lk_lo_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_lo_block0:
	# v1 = trunc.i64 v0
	# return v1
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_lo_end:
	.cfi_endproc
	.size "k_lo", .-"k_lo"
	.section	".text","ax",@progbits
	.globl "k_hi"
	.p2align	4
	.type	"k_hi",@function
"k_hi":
.Lk_hi_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_hi_block0:
	# v1 = iconst.i32 64
	# v2 = ushr v0, v1
	# v3 = trunc.i64 v2
	mov	rsi, rdi
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_hi_end:
	.cfi_endproc
	.size "k_hi", .-"k_hi"
	.section	".text","ax",@progbits
	.globl "k_mem"
	.p2align	4
	.type	"k_mem",@function
"k_mem":
.Lk_mem_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	push	r12
	.cfi_offset 12, -32
	push	r13
	.cfi_offset 13, -40
	sub	rsp, 8
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_mem_block0:
	# v2 = load.i128 v0
	mov	rax, qword ptr [rsi]
	mov	rdx, qword ptr [rsi + 8]
	mov	r8, rax
	mov	r9, rdx
	# v3 = load.i128 v1
	mov	rax, qword ptr [rdi]
	mov	rdx, qword ptr [rdi + 8]
	mov	rdi, rax
	mov	rbx, rdx
	# v4 = iconst.i128 1
	mov	eax, 1
	xor	edx, edx
	mov	r12, rax
	mov	r13, rdx
	# v5 = iadd v3, v4
	add	rdi, r12
	adc	rbx, r13
	# store v5, v0
	mov	rax, rdi
	mov	qword ptr [rsi], rax
	mov	rax, rbx
	mov	qword ptr [rsi + 8], rax
	# return v2
	mov	rax, r8
	mov	rdx, r9
	lea	rsp, [rbp + -24]
	pop	r13
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_mem_end:
	.cfi_endproc
	.size "k_mem", .-"k_mem"
	.section	".text","ax",@progbits
	.globl "k_minus_one"
	.p2align	4
	.type	"k_minus_one",@function
"k_minus_one":
.Lk_minus_one_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
.Lk_minus_one_block0:
	# v0 = iconst.i128 -1
	mov	rax, -1
	mov	rdx, -1
	mov	rsi, rax
	mov	rdi, rdx
	# return v0
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_minus_one_end:
	.cfi_endproc
	.size "k_minus_one", .-"k_minus_one"
	.section	".text","ax",@progbits
	.globl "k_args"
	.p2align	4
	.type	"k_args",@function
"k_args":
.Lk_args_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	sub	rsp, 8
	mov	r8, rdx
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_args_block0:
	# v3 = sext.i128 v0
	mov	rax, rsi
	mov	rdx, rax
	sar	rdx, 63
	mov	rsi, rax
	mov	rbx, rdx
	# v4 = iconst.i128 3
	# v5 = imul v1, v4
	mov	ecx, 3
	mov	rax, rdi
	mul	rcx
	imul	rcx, r8
	add	rdx, rcx
	mov	rdi, rax
	mov	r8, rdx
	# v6 = iadd v3, v5
	mov	rax, rsi
	add	rax, rdi
	mov	rdx, rbx
	adc	rdx, r8
	mov	rsi, rax
	mov	rdi, rdx
	# v7 = sext.i128 v2
	mov	rax, r9
	mov	rdx, rax
	sar	rdx, 63
	mov	r8, rax
	mov	r9, rdx
	# v8 = isub v6, v7
	sub	rsi, r8
	sbb	rdi, r9
	# return v8
	mov	rax, rsi
	mov	rdx, rdi
	lea	rsp, [rbp + -8]
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_args_end:
	.cfi_endproc
	.size "k_args", .-"k_args"
	.section	".text","ax",@progbits
	.globl "k_tail"
	.p2align	4
	.type	"k_tail",@function
"k_tail":
.Lk_tail_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	push	r12
	.cfi_offset 12, -32
	push	r13
	.cfi_offset 13, -40
	push	r14
	.cfi_offset 14, -48
	push	r15
	.cfi_offset 15, -56
	sub	rsp, 8
	mov	rbx, r8
	mov	r8, rdx
	mov	r12, r9
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
	mov	r13, qword ptr [rbp + 16]
	mov	r14, qword ptr [rbp + 32]
	mov	r15, qword ptr [rbp + 40]
	mov	rax, qword ptr [rbp + 48]
	mov	qword ptr [rbp + -48], rax
.Lk_tail_block0:
	# v9 = iadd v0, v1
	add	rsi, rdi
	# v10 = iadd v9, v2
	add	rsi, r8
	# v11 = iadd v10, v3
	add	rsi, r9
	# v12 = iadd v11, v4
	add	rsi, rbx
	# v13 = iadd v12, v5
	add	rsi, r12
	# v14 = iadd v13, v6
	add	rsi, r13
	# v15 = sext.i128 v14
	mov	rax, rsi
	mov	rdx, rax
	sar	rdx, 63
	mov	rsi, rax
	mov	rdi, rdx
	# v16 = iconst.i128 1000
	# v17 = imul v7, v16
	mov	ecx, 1000
	mov	rax, r14
	mul	rcx
	imul	rcx, r15
	add	rdx, rcx
	mov	r8, rax
	mov	r9, rdx
	# v18 = iadd v15, v17
	add	rsi, r8
	adc	rdi, r9
	# v19 = sext.i128 v8
	# v20 = iconst.i128 7
	# v21 = imul v19, v20
	mov	ecx, 7
	mov	rax, qword ptr [rbp + -48]
	imul	rcx
	mov	r8, rax
	mov	r9, rdx
	# v22 = iadd v18, v21
	add	rsi, r8
	adc	rdi, r9
	# return v22
	mov	rax, rsi
	mov	rdx, rdi
	lea	rsp, [rbp + -40]
	pop	r15
	pop	r14
	pop	r13
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_tail_end:
	.cfi_endproc
	.size "k_tail", .-"k_tail"
	.section	".text","ax",@progbits
	.globl "k_call_c"
	.p2align	4
	.type	"k_call_c",@function
"k_call_c":
.Lk_call_c_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	push	r12
	.cfi_offset 12, -32
	push	r13
	.cfi_offset 13, -40
	push	r14
	.cfi_offset 14, -48
	push	r15
	.cfi_offset 15, -56
	sub	rsp, 72
	mov	rbx, rdi
	mov	qword ptr [rbp + -64], rsi
.Lk_call_c_block0:
	# v1 = iconst.i64 1
	mov	r13d, 1
	# v2 = iconst.i64 2
	mov	r14d, 2
	# v3 = call @c_args(v1, v0, v2)
	mov	rdi, r13
	mov	rsi, rbx
	mov	rdx, qword ptr [rbp + -64]
	mov	rcx, r14
	call	"c_args"@PLT
	mov	qword ptr [rbp + -56], rax
	mov	qword ptr [rbp + -48], rdx
	# v4 = iconst.i64 3
	mov	esi, 3
	# v5 = iconst.i64 4
	mov	edi, 4
	# v6 = iconst.i64 5
	mov	r8d, 5
	# v7 = iconst.i64 6
	mov	r9d, 6
	# v8 = iconst.i64 7
	mov	r15d, 7
	# v9 = iconst.i64 -5
	mov	r12, -5
	# v10 = call @c_tail(v1, v2, v4, v5, v6, v7, v8, v0, v9)
	mov	qword ptr [rsp], r15
	mov	qword ptr [rsp + 16], rbx
	mov	rax, qword ptr [rbp + -64]
	mov	qword ptr [rsp + 24], rax
	mov	qword ptr [rsp + 32], r12
	mov	rdx, rsi
	mov	rsi, r14
	mov	rcx, rdi
	mov	rdi, r13
	call	"c_tail"@PLT
	mov	rsi, rax
	mov	rdi, rdx
	# v11 = iadd v3, v10
	mov	rax, qword ptr [rbp + -56]
	add	rax, rsi
	mov	rdx, qword ptr [rbp + -48]
	adc	rdx, rdi
	mov	rsi, rax
	mov	rdi, rdx
	# v12 = iadd v11, v0
	add	rsi, rbx
	adc	rdi, qword ptr [rbp + -64]
	# return v12
	mov	rax, rsi
	mov	rdx, rdi
	lea	rsp, [rbp + -40]
	pop	r15
	pop	r14
	pop	r13
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_call_c_end:
	.cfi_endproc
	.size "k_call_c", .-"k_call_c"
	.section	".text","ax",@progbits
	.globl "k_pow"
	.p2align	4
	.type	"k_pow",@function
"k_pow":
.Lk_pow_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	push	r12
	.cfi_offset 12, -32
	push	r13
	.cfi_offset 13, -40
	push	r14
	.cfi_offset 14, -48
	push	r15
	.cfi_offset 15, -56
	sub	rsp, 8
	mov	r8, rdx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_pow_block0:
	# v2 = iconst.i128 1
	mov	eax, 1
	xor	edx, edx
	mov	r9, rax
	mov	rbx, rdx
	# jump block1(v0, v1, v2)
.Lk_pow_block1:
	# brif v4, block2, block3(v5)
	test	r8, r8
	jne	".Lk_pow_block2"
	mov	rsi, r9
	mov	rdi, rbx
	jmp	".Lk_pow_block3"
.Lk_pow_block2:
	# v6 = iconst.i64 1
	# v7 = and v4, v6
	mov	r13, r8
	and	r13, 1
	# v8 = imul v5, v3
	mov	rax, r9
	mul	rsi
	mov	rcx, r9
	imul	rcx, rdi
	add	rdx, rcx
	mov	rcx, rbx
	imul	rcx, rsi
	add	rdx, rcx
	mov	r14, rax
	mov	r15, rdx
	# v9 = select v7, v8, v5
	test	r13, r13
	mov	rax, r9
	cmovne	rax, r14
	mov	rdx, rbx
	cmovne	rdx, r15
	mov	r9, rax
	mov	rbx, rdx
	# v10 = imul v3, v3
	mov	rax, rsi
	mul	rsi
	mov	rcx, rsi
	imul	rcx, rdi
	add	rdx, rcx
	mov	rcx, rdi
	imul	rcx, rsi
	add	rdx, rcx
	mov	rsi, rax
	mov	rdi, rdx
	# v11 = ushr v4, v6
	shr	r8, 1
	# jump block1(v10, v11, v9)
	jmp	".Lk_pow_block1"
.Lk_pow_block3:
	# return v12
	mov	rax, rsi
	mov	rdx, rdi
	lea	rsp, [rbp + -40]
	pop	r15
	pop	r14
	pop	r13
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_pow_end:
	.cfi_endproc
	.size "k_pow", .-"k_pow"
	.section	".text","ax",@progbits
	.globl "k_tail16"
	.p2align	4
	.type	"k_tail16",@function
"k_tail16":
.Lk_tail16_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	push	r12
	.cfi_offset 12, -32
	push	r13
	.cfi_offset 13, -40
	push	r14
	.cfi_offset 14, -48
	push	r15
	.cfi_offset 15, -56
	sub	rsp, 24
	mov	rbx, r8
	mov	r8, rdx
	mov	r12, r9
	mov	r9, rcx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
	mov	r13, qword ptr [rbp + 16]
	mov	r14, qword ptr [rbp + 24]
	mov	r15, qword ptr [rbp + 32]
	mov	rax, qword ptr [rbp + 48]
	mov	qword ptr [rbp + -64], rax
	mov	rax, qword ptr [rbp + 56]
	mov	qword ptr [rbp + -56], rax
.Lk_tail16_block0:
	# v10 = iadd v0, v1
	add	rsi, rdi
	# v11 = iadd v10, v2
	add	rsi, r8
	# v12 = iadd v11, v3
	add	rsi, r9
	# v13 = iadd v12, v4
	add	rsi, rbx
	# v14 = iadd v13, v5
	add	rsi, r12
	# v15 = iadd v14, v6
	add	rsi, r13
	# v16 = iadd v15, v7
	add	rsi, r14
	# v17 = iconst.i64 3
	# v18 = imul v8, v17
	imul	rdi, r15, 3
	# v19 = iadd v16, v18
	add	rsi, rdi
	# v20 = sext.i128 v19
	mov	rax, rsi
	mov	rdx, rax
	sar	rdx, 63
	mov	rsi, rax
	mov	rdi, rdx
	# v21 = iconst.i128 1000
	# v22 = imul v9, v21
	mov	ecx, 1000
	mov	rax, qword ptr [rbp + -64]
	mul	rcx
	imul	rcx, qword ptr [rbp + -56]
	add	rdx, rcx
	mov	r8, rax
	mov	r9, rdx
	# v23 = iadd v20, v22
	add	rsi, r8
	adc	rdi, r9
	# return v23
	mov	rax, rsi
	mov	rdx, rdi
	lea	rsp, [rbp + -40]
	pop	r15
	pop	r14
	pop	r13
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_tail16_end:
	.cfi_endproc
	.size "k_tail16", .-"k_tail16"
	.section	".text","ax",@progbits
	.globl "k_rem_live"
	.p2align	4
	.type	"k_rem_live",@function
"k_rem_live":
.Lk_rem_live_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	push	r12
	.cfi_offset 12, -32
	push	r13
	.cfi_offset 13, -40
	push	r14
	.cfi_offset 14, -48
	push	r15
	.cfi_offset 15, -56
	sub	rsp, 8
	mov	rbx, rdi
	mov	r12, rsi
	mov	r13, rdx
	mov	r14, rcx
	mov	r15, r8
.Lk_rem_live_block0:
	# v3 = urem v0, v1
	mov	rax, r13
	or	rax, r14
	je	".Lk_rem_live_trap"
	mov	rdi, rbx
	mov	rsi, r12
	mov	rdx, r13
	mov	rcx, r14
	call	"__umodti3"@PLT
	mov	rsi, rax
	mov	rdi, rdx
	# v4 = iadd v3, v0
	add	rsi, rbx
	adc	rdi, r12
	# v5 = iadd v4, v1
	add	rsi, r13
	adc	rdi, r14
	# v6 = sext.i128 v2
	mov	rax, r15
	mov	rdx, rax
	sar	rdx, 63
	mov	r8, rax
	mov	r9, rdx
	# v7 = iadd v5, v6
	add	rsi, r8
	adc	rdi, r9
	# return v7
	mov	rax, rsi
	mov	rdx, rdi
	lea	rsp, [rbp + -40]
	pop	r15
	pop	r14
	pop	r13
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
	.cfi_def_cfa 6, 16
.Lk_rem_live_trap:
	ud2
.Lk_rem_live_end:
	.cfi_endproc
	.size "k_rem_live", .-"k_rem_live"
	.section	".text","ax",@progbits
	.globl "k_wide_unsigned"
	.p2align	4
	.type	"k_wide_unsigned",@function
"k_wide_unsigned":
.Lk_wide_unsigned_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r8, rdx
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_wide_unsigned_block0:
	# v3 = uext.i128 v0
	# v4 = uext.i128 v1
	# v5 = imul v3, v4
	mov	rax, rsi
	mul	rdi
	mov	rsi, rax
	mov	r9, rdx
	# v6 = uext.i128 v2
	# v7 = iadd v6, v5
	mov	ecx, r8d
	add	rsi, rcx
	adc	r9, 0
	# v8 = isub v7, v4
	mov	rax, rsi
	sub	rax, rdi
	mov	rdx, r9
	sbb	rdx, 0
	mov	rsi, rax
	mov	rdi, rdx
	# v9 = imul v8, v6
	mov	ecx, r8d
	mov	rax, rsi
	mul	rcx
	imul	rcx, rdi
	add	rdx, rcx
	mov	rsi, rax
	mov	rdi, rdx
	# return v9
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_wide_unsigned_end:
	.cfi_endproc
	.size "k_wide_unsigned", .-"k_wide_unsigned"
	.section	".text","ax",@progbits
	.globl "k_wide_signed"
	.p2align	4
	.type	"k_wide_signed",@function
"k_wide_signed":
.Lk_wide_signed_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_wide_signed_block0:
	# v2 = sext.i128 v0
	# v3 = sext.i128 v1
	# v4 = imul v2, v3
	movsxd	rcx, edi
	mov	rax, rsi
	imul	rcx
	mov	rsi, rax
	mov	rdi, rdx
	# return v4
	mov	rax, rsi
	mov	rdx, rdi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_wide_signed_end:
	.cfi_endproc
	.size "k_wide_signed", .-"k_wide_signed"
	.section	".text","ax",@progbits
	.globl "k_extract"
	.p2align	4
	.type	"k_extract",@function
"k_extract":
.Lk_extract_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	push	r12
	.cfi_offset 12, -32
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_extract_block0:
	# v1 = iconst.i128 51
	mov	eax, 51
	xor	edx, edx
	mov	r8, rax
	mov	r9, rdx
	# v2 = ushr v0, v1
	# v3 = trunc.i64 v2
	mov	rax, rsi
	mov	rdx, rdi
	shrd	rax, rdx, 51
	mov	r8, rax
	# v4 = iconst.i128 70
	mov	eax, 70
	xor	edx, edx
	mov	r9, rax
	mov	rbx, rdx
	# v5 = sshr v0, v4
	# v6 = trunc.i64 v5
	mov	r9, rdi
	sar	r9, 6
	# v7 = iconst.i128 64
	mov	eax, 64
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v8 = ushr v0, v7
	# v9 = trunc.i64 v8
	mov	rsi, rdi
	# v10 = xor v3, v6
	mov	rdi, r8
	xor	rdi, r9
	# v11 = xor v10, v9
	xor	rsi, rdi
	# return v11
	mov	rax, rsi
	lea	rsp, [rbp + -16]
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_extract_end:
	.cfi_endproc
	.size "k_extract", .-"k_extract"
	.section	".text","ax",@progbits
	.globl "k_literal"
	.p2align	4
	.type	"k_literal",@function
"k_literal":
.Lk_literal_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	push	r12
	.cfi_offset 12, -32
	mov	r11, rsi
	mov	rsi, rdi
	mov	rdi, r11
.Lk_literal_block0:
	# v1 = iconst.i128 13
	mov	eax, 13
	xor	edx, edx
	mov	r8, rax
	mov	r9, rdx
	# v2 = shl v0, v1
	mov	rax, rsi
	mov	rdx, rdi
	shld	rdx, rax, 13
	shl	rax, 13
	mov	r8, rax
	mov	r9, rdx
	# v3 = iconst.i128 64
	mov	eax, 64
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v4 = shl v0, v3
	mov	rdx, rsi
	xor	eax, eax
	mov	rbx, rax
	mov	r12, rdx
	# v5 = isub v2, v4
	sub	r8, rbx
	sbb	r9, r12
	# v6 = iconst.i128 70
	mov	eax, 70
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v7 = shl v0, v6
	mov	rdx, rsi
	xor	eax, eax
	shl	rdx, 6
	mov	rbx, rax
	mov	r12, rdx
	# v8 = isub v5, v7
	sub	r8, rbx
	sbb	r9, r12
	# v9 = iconst.i128 13
	mov	eax, 13
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v10 = ushr v0, v9
	mov	rax, rsi
	mov	rdx, rdi
	shrd	rax, rdx, 13
	shr	rdx, 13
	mov	rbx, rax
	mov	r12, rdx
	# v11 = isub v8, v10
	sub	r8, rbx
	sbb	r9, r12
	# v12 = iconst.i128 70
	mov	eax, 70
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v13 = ushr v0, v12
	mov	rax, rdi
	xor	edx, edx
	shr	rax, 6
	mov	rbx, rax
	mov	r12, rdx
	# v14 = isub v11, v13
	sub	r8, rbx
	sbb	r9, r12
	# v15 = iconst.i128 13
	mov	eax, 13
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v16 = sshr v0, v15
	mov	rax, rsi
	mov	rdx, rdi
	shrd	rax, rdx, 13
	sar	rdx, 13
	mov	rbx, rax
	mov	r12, rdx
	# v17 = isub v14, v16
	sub	r8, rbx
	sbb	r9, r12
	# v18 = iconst.i128 64
	mov	eax, 64
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v19 = sshr v0, v18
	mov	rax, rdi
	mov	rdx, rax
	sar	rdx, 63
	mov	rbx, rax
	mov	r12, rdx
	# v20 = isub v17, v19
	sub	r8, rbx
	sbb	r9, r12
	# v21 = iconst.i128 70
	mov	eax, 70
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v22 = sshr v0, v21
	mov	rax, rdi
	mov	rdx, rax
	sar	rdx, 63
	sar	rax, 6
	mov	rbx, rax
	mov	r12, rdx
	# v23 = isub v20, v22
	sub	r8, rbx
	sbb	r9, r12
	# v24 = iconst.i128 13
	mov	eax, 13
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v25 = rotl v0, v24
	mov	rax, rsi
	mov	rdx, rdi
	mov	rcx, rdx
	shld	rdx, rax, 13
	shld	rax, rcx, 13
	mov	rbx, rax
	mov	r12, rdx
	# v26 = isub v23, v25
	sub	r8, rbx
	sbb	r9, r12
	# v27 = iconst.i128 70
	mov	eax, 70
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v28 = rotl v0, v27
	mov	rax, rdi
	mov	rdx, rsi
	mov	rcx, rdx
	shld	rdx, rax, 6
	shld	rax, rcx, 6
	mov	rbx, rax
	mov	r12, rdx
	# v29 = isub v26, v28
	sub	r8, rbx
	sbb	r9, r12
	# v30 = iconst.i128 13
	mov	eax, 13
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v31 = rotr v0, v30
	mov	rax, rsi
	mov	rdx, rdi
	mov	rcx, rax
	shrd	rax, rdx, 13
	shrd	rdx, rcx, 13
	mov	rbx, rax
	mov	r12, rdx
	# v32 = isub v29, v31
	sub	r8, rbx
	sbb	r9, r12
	# v33 = iconst.i128 64
	mov	eax, 64
	xor	edx, edx
	mov	rbx, rax
	mov	r12, rdx
	# v34 = rotr v0, v33
	mov	rax, rdi
	mov	rdx, rsi
	mov	rsi, rax
	mov	rdi, rdx
	# v35 = isub v32, v34
	mov	rax, r8
	sub	rax, rsi
	mov	rdx, r9
	sbb	rdx, rdi
	mov	rsi, rax
	mov	rdi, rdx
	# return v35
	mov	rax, rsi
	mov	rdx, rdi
	lea	rsp, [rbp + -16]
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_literal_end:
	.cfi_endproc
	.size "k_literal", .-"k_literal"
	.section	".note.GNU-stack","",@progbits
