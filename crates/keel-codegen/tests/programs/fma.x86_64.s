	.intel_syntax noprefix
	.section	".text","ax",@progbits
	.globl "k_fma_f64"
	.p2align	4
	.type	"k_fma_f64",@function
"k_fma_f64":
.Lk_fma_f64_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
.Lk_fma_f64_block0:
	# v3 = fma v0, v1, v2
	call	"fma"@PLT
	# return v3
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_fma_f64_end:
	.cfi_endproc
	.size "k_fma_f64", .-"k_fma_f64"
	.section	".text","ax",@progbits
	.globl "k_fma_f32"
	.p2align	4
	.type	"k_fma_f32",@function
"k_fma_f32":
.Lk_fma_f32_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
.Lk_fma_f32_block0:
	# v3 = fma v0, v1, v2
	call	"fmaf"@PLT
	# return v3
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_fma_f32_end:
	.cfi_endproc
	.size "k_fma_f32", .-"k_fma_f32"
	.section	".text","ax",@progbits
	.globl "k_copysign_f64"
	.p2align	4
	.type	"k_copysign_f64",@function
"k_copysign_f64":
.Lk_copysign_f64_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
.Lk_copysign_f64_block0:
	# v2 = fcopysign v0, v1
	movaps	xmm15, xmm1
	andpd	xmm15, xmmword ptr [rip + ".Lk_copysign_f64_sign64"]
	andpd	xmm0, xmmword ptr [rip + ".Lk_copysign_f64_fabs64"]
	orpd	xmm0, xmm15
	# return v2
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_copysign_f64_end:
	.cfi_endproc
	.size "k_copysign_f64", .-"k_copysign_f64"
	.p2align	4
.Lk_copysign_f64_fabs64:
	.byte	255, 255, 255, 255, 255, 255, 255, 127
	.byte	255, 255, 255, 255, 255, 255, 255, 127
	.p2align	4
.Lk_copysign_f64_sign64:
	.byte	0, 0, 0, 0, 0, 0, 0, 128
	.byte	0, 0, 0, 0, 0, 0, 0, 128
	.section	".text","ax",@progbits
	.globl "k_copysign_f32"
	.p2align	4
	.type	"k_copysign_f32",@function
"k_copysign_f32":
.Lk_copysign_f32_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
.Lk_copysign_f32_block0:
	# v2 = fcopysign v0, v1
	movaps	xmm15, xmm1
	andps	xmm15, xmmword ptr [rip + ".Lk_copysign_f32_sign32"]
	andps	xmm0, xmmword ptr [rip + ".Lk_copysign_f32_fabs32"]
	orps	xmm0, xmm15
	# return v2
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_copysign_f32_end:
	.cfi_endproc
	.size "k_copysign_f32", .-"k_copysign_f32"
	.p2align	4
.Lk_copysign_f32_fabs32:
	.byte	255, 255, 255, 127, 255, 255, 255, 127
	.byte	255, 255, 255, 127, 255, 255, 255, 127
	.p2align	4
.Lk_copysign_f32_sign32:
	.byte	0, 0, 0, 128, 0, 0, 0, 128
	.byte	0, 0, 0, 128, 0, 0, 0, 128
	.section	".text","ax",@progbits
	.globl "k_const_fma"
	.p2align	4
	.type	"k_const_fma",@function
"k_const_fma":
.Lk_const_fma_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
.Lk_const_fma_block0:
	# v0 = fconst.f64 0.1
	movsd	xmm0, qword ptr [rip + ".Lk_const_fma_f64_3fb999999999999a"]
	# v1 = fconst.f64 10.0
	movsd	xmm1, qword ptr [rip + ".Lk_const_fma_f64_4024000000000000"]
	# v2 = fconst.f64 -1.0
	movsd	xmm2, qword ptr [rip + ".Lk_const_fma_f64_bff0000000000000"]
	# v3 = fma v0, v1, v2
	call	"fma"@PLT
	# return v3
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_const_fma_end:
	.cfi_endproc
	.size "k_const_fma", .-"k_const_fma"
	.p2align	3
.Lk_const_fma_f64_3fb999999999999a:
	.byte	154, 153, 153, 153, 153, 153, 185, 63
.Lk_const_fma_f64_4024000000000000:
	.byte	0, 0, 0, 0, 0, 0, 36, 64
.Lk_const_fma_f64_bff0000000000000:
	.byte	0, 0, 0, 0, 0, 0, 240, 191
	.section	".text","ax",@progbits
	.globl "k_const_copysign"
	.p2align	4
	.type	"k_const_copysign",@function
"k_const_copysign":
.Lk_const_copysign_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
.Lk_const_copysign_block0:
	# v0 = fconst.f64 0x7ff8000000000123
	movsd	xmm0, qword ptr [rip + ".Lk_const_copysign_f64_7ff8000000000123"]
	# v1 = fconst.f64 -2.0
	movsd	xmm1, qword ptr [rip + ".Lk_const_copysign_f64_c000000000000000"]
	# v2 = fcopysign v0, v1
	movaps	xmm15, xmm1
	andpd	xmm15, xmmword ptr [rip + ".Lk_const_copysign_sign64"]
	andpd	xmm0, xmmword ptr [rip + ".Lk_const_copysign_fabs64"]
	orpd	xmm0, xmm15
	# v3 = bitcast.i64 v2
	movq	rsi, xmm0
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_const_copysign_end:
	.cfi_endproc
	.size "k_const_copysign", .-"k_const_copysign"
	.p2align	4
.Lk_const_copysign_fabs64:
	.byte	255, 255, 255, 255, 255, 255, 255, 127
	.byte	255, 255, 255, 255, 255, 255, 255, 127
	.p2align	4
.Lk_const_copysign_sign64:
	.byte	0, 0, 0, 0, 0, 0, 0, 128
	.byte	0, 0, 0, 0, 0, 0, 0, 128
	.p2align	3
.Lk_const_copysign_f64_7ff8000000000123:
	.byte	35, 1, 0, 0, 0, 0, 248, 127
.Lk_const_copysign_f64_c000000000000000:
	.byte	0, 0, 0, 0, 0, 0, 0, 192
	.section	".text","ax",@progbits
	.globl "k_const_copysign_f32"
	.p2align	4
	.type	"k_const_copysign_f32",@function
"k_const_copysign_f32":
.Lk_const_copysign_f32_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
.Lk_const_copysign_f32_block0:
	# v0 = fconst.f32 0xffc00042
	movss	xmm0, dword ptr [rip + ".Lk_const_copysign_f32_f32_ffc00042"]
	# v1 = fconst.f32 0.0
	xorps	xmm1, xmm1
	# v2 = fcopysign v0, v1
	movaps	xmm15, xmm1
	andps	xmm15, xmmword ptr [rip + ".Lk_const_copysign_f32_sign32"]
	andps	xmm0, xmmword ptr [rip + ".Lk_const_copysign_f32_fabs32"]
	orps	xmm0, xmm15
	# v3 = bitcast.i32 v2
	movd	esi, xmm0
	# return v3
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_const_copysign_f32_end:
	.cfi_endproc
	.size "k_const_copysign_f32", .-"k_const_copysign_f32"
	.p2align	4
.Lk_const_copysign_f32_fabs32:
	.byte	255, 255, 255, 127, 255, 255, 255, 127
	.byte	255, 255, 255, 127, 255, 255, 255, 127
	.p2align	4
.Lk_const_copysign_f32_sign32:
	.byte	0, 0, 0, 128, 0, 0, 0, 128
	.byte	0, 0, 0, 128, 0, 0, 0, 128
	.p2align	2
.Lk_const_copysign_f32_f32_ffc00042:
	.byte	66, 0, 192, 255
	.section	".note.GNU-stack","",@progbits
