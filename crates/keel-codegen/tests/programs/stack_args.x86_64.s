	.intel_syntax noprefix
	.section	".text","ax",@progbits
	.globl "k_many"
	.p2align	4
	.type	"k_many",@function
"k_many":
.Lk_many_begin:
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
	sub	rsp, 40
	mov	rbx, r8
	mov	r8, rdx
	mov	r12, r9
	mov	r9, rcx
	movq	xmm14, rsi
	mov	rsi, rdi
	movq	rdi, xmm14
	mov	r13, qword ptr [rbp + 16]
	mov	r14, qword ptr [rbp + 24]
	mov	rax, qword ptr [rbp + 32]
	mov	qword ptr [rbp + -80], rax
	mov	rax, qword ptr [rbp + 40]
	mov	qword ptr [rbp + -72], rax
	mov	rax, qword ptr [rbp + 48]
	mov	qword ptr [rbp + -64], rax
	movss	xmm8, dword ptr [rbp + 56]
	movsd	xmm9, qword ptr [rbp + 64]
	mov	rax, qword ptr [rbp + 72]
	mov	qword ptr [rbp + -56], rax
.Lk_many_block0:
	# v22 = iconst.i64 1
	# v23 = imul v0, v22
	imul	rsi, rsi, 1
	# v24 = iconst.i64 2
	# v25 = imul v1, v24
	imul	rdi, rdi, 2
	# v26 = iadd v23, v25
	add	rsi, rdi
	# v27 = iconst.i64 3
	# v28 = imul v2, v27
	imul	rdi, r8, 3
	# v29 = iadd v26, v28
	add	rsi, rdi
	# v30 = iconst.i64 4
	# v31 = imul v3, v30
	imul	rdi, r9, 4
	# v32 = iadd v29, v31
	add	rsi, rdi
	# v33 = iconst.i64 5
	# v34 = imul v4, v33
	imul	rdi, rbx, 5
	# v35 = iadd v32, v34
	add	rsi, rdi
	# v36 = iconst.i64 6
	# v37 = imul v5, v36
	imul	rdi, r12, 6
	# v38 = iadd v35, v37
	add	rsi, rdi
	# v39 = iconst.i64 7
	# v40 = imul v6, v39
	imul	rdi, r13, 7
	# v41 = iadd v38, v40
	add	rsi, rdi
	# v42 = iconst.i64 8
	# v43 = imul v7, v42
	imul	rdi, r14, 8
	# v44 = iadd v41, v43
	add	rsi, rdi
	# v45 = sitofp.f64 v44
	xorps	xmm10, xmm10
	cvtsi2sd	xmm10, rsi
	# v46 = fconst.f64 11.0
	# v47 = fmul v8, v46
	mulsd	xmm0, qword ptr [rip + ".Lk_many_f64_4026000000000000"]
	# v48 = fconst.f64 12.0
	# v49 = fmul v9, v48
	mulsd	xmm1, qword ptr [rip + ".Lk_many_f64_4028000000000000"]
	# v50 = fadd v47, v49
	addsd	xmm0, xmm1
	# v51 = fconst.f64 13.0
	# v52 = fmul v10, v51
	movaps	xmm1, xmm2
	mulsd	xmm1, qword ptr [rip + ".Lk_many_f64_402a000000000000"]
	# v53 = fadd v50, v52
	addsd	xmm0, xmm1
	# v54 = fconst.f64 14.0
	# v55 = fmul v11, v54
	movaps	xmm1, xmm3
	mulsd	xmm1, qword ptr [rip + ".Lk_many_f64_402c000000000000"]
	# v56 = fadd v53, v55
	addsd	xmm0, xmm1
	# v57 = fconst.f64 15.0
	# v58 = fmul v12, v57
	movaps	xmm1, xmm4
	mulsd	xmm1, qword ptr [rip + ".Lk_many_f64_402e000000000000"]
	# v59 = fadd v56, v58
	addsd	xmm0, xmm1
	# v60 = fconst.f64 16.0
	# v61 = fmul v13, v60
	movaps	xmm1, xmm5
	mulsd	xmm1, qword ptr [rip + ".Lk_many_f64_4030000000000000"]
	# v62 = fadd v59, v61
	addsd	xmm0, xmm1
	# v63 = fconst.f64 17.0
	# v64 = fmul v14, v63
	movaps	xmm1, xmm6
	mulsd	xmm1, qword ptr [rip + ".Lk_many_f64_4031000000000000"]
	# v65 = fadd v62, v64
	addsd	xmm0, xmm1
	# v66 = fconst.f64 18.0
	# v67 = fmul v15, v66
	movaps	xmm1, xmm7
	mulsd	xmm1, qword ptr [rip + ".Lk_many_f64_4032000000000000"]
	# v68 = fadd v65, v67
	addsd	xmm0, xmm1
	# v69 = fadd v45, v68
	movaps	xmm13, xmm10
	addsd	xmm13, xmm0
	movaps	xmm0, xmm13
	# v70 = sitofp.f64 v16
	mov	rax, qword ptr [rbp + -80]
	xorps	xmm1, xmm1
	cvtsi2sd	xmm1, eax
	# v71 = fconst.f64 101.0
	# v72 = fmul v70, v71
	mulsd	xmm1, qword ptr [rip + ".Lk_many_f64_4059400000000000"]
	# v73 = sitofp.f64 v17
	mov	rax, qword ptr [rbp + -72]
	xorps	xmm2, xmm2
	cvtsi2sd	xmm2, rax
	# v74 = fconst.f64 103.0
	# v75 = fmul v73, v74
	mulsd	xmm2, qword ptr [rip + ".Lk_many_f64_4059c00000000000"]
	# v76 = sitofp.f64 v18
	mov	rax, qword ptr [rbp + -64]
	xorps	xmm3, xmm3
	cvtsi2sd	xmm3, eax
	# v77 = fconst.f64 107.0
	# v78 = fmul v76, v77
	mulsd	xmm3, qword ptr [rip + ".Lk_many_f64_405ac00000000000"]
	# v79 = fpext.f64 v19
	cvtss2sd	xmm4, xmm8
	# v80 = fconst.f64 109.0
	# v81 = fmul v79, v80
	mulsd	xmm4, qword ptr [rip + ".Lk_many_f64_405b400000000000"]
	# v82 = fconst.f64 113.0
	# v83 = fmul v20, v82
	movaps	xmm5, xmm9
	mulsd	xmm5, qword ptr [rip + ".Lk_many_f64_405c400000000000"]
	# v84 = sitofp.f64 v21
	mov	rax, qword ptr [rbp + -56]
	xorps	xmm6, xmm6
	cvtsi2sd	xmm6, eax
	# v85 = fconst.f64 127.0
	# v86 = fmul v84, v85
	mulsd	xmm6, qword ptr [rip + ".Lk_many_f64_405fc00000000000"]
	# v87 = fadd v69, v72
	addsd	xmm0, xmm1
	# v88 = fadd v87, v75
	addsd	xmm0, xmm2
	# v89 = fadd v88, v78
	addsd	xmm0, xmm3
	# v90 = fadd v89, v81
	addsd	xmm0, xmm4
	# v91 = fadd v90, v83
	addsd	xmm0, xmm5
	# v92 = fadd v91, v86
	addsd	xmm0, xmm6
	# return v92
	lea	rsp, [rbp + -40]
	pop	r15
	pop	r14
	pop	r13
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_many_end:
	.cfi_endproc
	.size "k_many", .-"k_many"
	.p2align	3
.Lk_many_f64_4026000000000000:
	.byte	0, 0, 0, 0, 0, 0, 38, 64
.Lk_many_f64_4028000000000000:
	.byte	0, 0, 0, 0, 0, 0, 40, 64
.Lk_many_f64_402a000000000000:
	.byte	0, 0, 0, 0, 0, 0, 42, 64
.Lk_many_f64_402c000000000000:
	.byte	0, 0, 0, 0, 0, 0, 44, 64
.Lk_many_f64_402e000000000000:
	.byte	0, 0, 0, 0, 0, 0, 46, 64
.Lk_many_f64_4030000000000000:
	.byte	0, 0, 0, 0, 0, 0, 48, 64
.Lk_many_f64_4031000000000000:
	.byte	0, 0, 0, 0, 0, 0, 49, 64
.Lk_many_f64_4032000000000000:
	.byte	0, 0, 0, 0, 0, 0, 50, 64
.Lk_many_f64_4059400000000000:
	.byte	0, 0, 0, 0, 0, 64, 89, 64
.Lk_many_f64_4059c00000000000:
	.byte	0, 0, 0, 0, 0, 192, 89, 64
.Lk_many_f64_405ac00000000000:
	.byte	0, 0, 0, 0, 0, 192, 90, 64
.Lk_many_f64_405b400000000000:
	.byte	0, 0, 0, 0, 0, 64, 91, 64
.Lk_many_f64_405c400000000000:
	.byte	0, 0, 0, 0, 0, 64, 92, 64
.Lk_many_f64_405fc00000000000:
	.byte	0, 0, 0, 0, 0, 192, 95, 64
	.section	".text","ax",@progbits
	.globl "k_call_many"
	.p2align	4
	.type	"k_call_many",@function
"k_call_many":
.Lk_call_many_begin:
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
	sub	rsp, 104
	mov	qword ptr [rbp + -80], rsi
	mov	rsi, rdi
.Lk_call_many_block0:
	# v2 = iconst.i64 1
	# v3 = iadd v0, v2
	lea	rax, [rsi + 1]
	mov	qword ptr [rbp + -72], rax
	# v4 = iadd v3, v2
	mov	rax, qword ptr [rbp + -72]
	add	rax, 1
	mov	qword ptr [rbp + -64], rax
	# v5 = iadd v4, v2
	mov	rax, qword ptr [rbp + -64]
	add	rax, 1
	mov	qword ptr [rbp + -56], rax
	# v6 = iadd v5, v2
	mov	rax, qword ptr [rbp + -56]
	lea	r13, [rax + 1]
	# v7 = iadd v6, v2
	lea	r14, [r13 + 1]
	# v8 = iadd v7, v2
	lea	r15, [r14 + 1]
	# v9 = iadd v8, v2
	lea	rax, [r15 + 1]
	mov	qword ptr [rbp + -48], rax
	# v10 = sitofp.f64 v0
	xorps	xmm0, xmm0
	cvtsi2sd	xmm0, rsi
	# v11 = fconst.f64 0.25
	# v12 = fmul v10, v11
	movaps	xmm1, xmm0
	mulsd	xmm1, qword ptr [rip + ".Lk_call_many_f64_3fd0000000000000"]
	# v13 = fadd v12, v12
	movaps	xmm2, xmm1
	addsd	xmm2, xmm1
	# v14 = fadd v13, v12
	movaps	xmm3, xmm2
	addsd	xmm3, xmm1
	# v15 = fadd v14, v12
	movaps	xmm4, xmm3
	addsd	xmm4, xmm1
	# v16 = fadd v15, v12
	movaps	xmm5, xmm4
	addsd	xmm5, xmm1
	# v17 = fadd v16, v12
	movaps	xmm6, xmm5
	addsd	xmm6, xmm1
	# v18 = fadd v17, v12
	movaps	xmm7, xmm6
	addsd	xmm7, xmm1
	# v19 = fadd v18, v12
	movaps	xmm8, xmm7
	addsd	xmm8, xmm1
	# v20 = trunc.i32 v0
	mov	rdi, rsi
	# v21 = ineg v20
	mov	r8, rdi
	neg	r8d
	# v22 = iconst.i64 33
	# v23 = shl v0, v22
	mov	r9, rsi
	shl	r9, 33
	# v24 = iconst.i32 7
	mov	ebx, 7
	# v25 = isub v24, v20
	sub	ebx, edi
	# v26 = fptrunc.f32 v10
	cvtsd2ss	xmm9, xmm0
	# v27 = fconst.f32 0.125
	# v28 = fmul v26, v27
	mulss	xmm9, dword ptr [rip + ".Lk_call_many_f32_3e000000"]
	# v29 = fconst.f64 1.5
	# v30 = fmul v10, v29
	mulsd	xmm0, qword ptr [rip + ".Lk_call_many_f64_3ff8000000000000"]
	# v31 = iconst.i32 1000
	# v32 = imul v20, v31
	imul	edi, edi, 1000
	# v33 = call_indirect v1(v0, v3, v4, v5, v6, v7, v8, v9, v12, v13, v14, v15, v16, v17, v18, v19, v21, v23, v25, v28, v30, v32) : (i64, i64, i64, i64, i64, i64, i64, i64, f64, f64, f64, f64, f64, f64, f64, f64, i32, i64, i32, f32, f64, i32) -> f64 cc(c)
	mov	qword ptr [rsp], r15
	mov	rax, qword ptr [rbp + -48]
	mov	qword ptr [rsp + 8], rax
	mov	qword ptr [rsp + 16], r8
	mov	qword ptr [rsp + 24], r9
	mov	qword ptr [rsp + 32], rbx
	movsd	qword ptr [rsp + 40], xmm9
	movsd	qword ptr [rsp + 48], xmm0
	mov	qword ptr [rsp + 56], rdi
	mov	rdi, rsi
	mov	rsi, qword ptr [rbp + -72]
	mov	rdx, qword ptr [rbp + -64]
	mov	rcx, qword ptr [rbp + -56]
	mov	r8, r13
	mov	r9, r14
	movaps	xmm0, xmm1
	movaps	xmm1, xmm2
	movaps	xmm2, xmm3
	movaps	xmm3, xmm4
	movaps	xmm4, xmm5
	movaps	xmm5, xmm6
	movaps	xmm6, xmm7
	movaps	xmm7, xmm8
	mov	r10, qword ptr [rbp + -80]
	call	r10
	# return v33
	lea	rsp, [rbp + -40]
	pop	r15
	pop	r14
	pop	r13
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_call_many_end:
	.cfi_endproc
	.size "k_call_many", .-"k_call_many"
	.p2align	3
.Lk_call_many_f64_3fd0000000000000:
	.byte	0, 0, 0, 0, 0, 0, 208, 63
.Lk_call_many_f64_3ff8000000000000:
	.byte	0, 0, 0, 0, 0, 0, 248, 63
	.p2align	2
.Lk_call_many_f32_3e000000:
	.byte	0, 0, 0, 62
	.section	".text","ax",@progbits
	.globl "k_call_c_many"
	.p2align	4
	.type	"k_call_c_many",@function
"k_call_c_many":
.Lk_call_c_many_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	mov	rsi, rdi
.Lk_call_c_many_block0:
	# v1 = symbol_addr @c_many
	mov	rdi, qword ptr [rip + "c_many"@GOTPCREL]
	# v2 = call @k_call_many(v0, v1)
	mov	r11, rdi
	mov	rdi, rsi
	mov	rsi, r11
	call	"k_call_many"
	# return v2
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_call_c_many_end:
	.cfi_endproc
	.size "k_call_c_many", .-"k_call_c_many"
	.section	".text","ax",@progbits
	.globl "k_print"
	.p2align	4
	.type	"k_print",@function
"k_print":
.Lk_print_begin:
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
.Lk_print_block0:
	# v0 = symbol_addr @fmt
	lea	rax, [rip + "fmt"]
	mov	qword ptr [rbp + -64], rax
	# v1 = iconst.i32 7
	mov	eax, 7
	mov	qword ptr [rbp + -56], rax
	# v2 = fconst.f64 2.5
	movsd	xmm0, qword ptr [rip + ".Lk_print_f64_4004000000000000"]
	# v3 = symbol_addr @hi
	lea	rax, [rip + "hi"]
	mov	qword ptr [rbp + -48], rax
	# v4 = iconst.i64 123456789012
	movabs	r9, 123456789012
	# v5 = iconst.i32 -1
	mov	ebx, 4294967295
	# v6 = iconst.i32 2
	mov	r12d, 2
	# v7 = iconst.i32 3
	mov	r13d, 3
	# v8 = iconst.i32 4
	mov	r14d, 4
	# v9 = iconst.i32 5
	mov	r15d, 5
	# v10 = iconst.i32 6
	mov	esi, 6
	# v11 = iconst.i32 7
	mov	edi, 7
	# v12 = iconst.i32 8
	mov	r8d, 8
	# v13 = call @printf(v0, v1, v2, v3, v4, v5, v6, v7, v8, v9, v10, v11, v12)
	mov	qword ptr [rsp], r13
	mov	qword ptr [rsp + 8], r14
	mov	qword ptr [rsp + 16], r15
	mov	qword ptr [rsp + 24], rsi
	mov	qword ptr [rsp + 32], rdi
	mov	qword ptr [rsp + 40], r8
	mov	rdi, qword ptr [rbp + -64]
	mov	rsi, qword ptr [rbp + -56]
	mov	rdx, qword ptr [rbp + -48]
	mov	rcx, r9
	mov	r8, rbx
	mov	r9, r12
	mov	eax, 1
	call	"printf"@PLT
	mov	rsi, rax
	# v14 = symbol_addr @plain
	lea	rsi, [rip + "plain"]
	# v15 = call @printf(v14)
	mov	rdi, rsi
	mov	eax, 0
	call	"printf"@PLT
	mov	rsi, rax
	# return
	lea	rsp, [rbp + -40]
	pop	r15
	pop	r14
	pop	r13
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_print_end:
	.cfi_endproc
	.size "k_print", .-"k_print"
	.p2align	3
.Lk_print_f64_4004000000000000:
	.byte	0, 0, 0, 0, 0, 0, 4, 64
	.section	".text","ax",@progbits
	.globl "k_vsum"
	.p2align	4
	.type	"k_vsum",@function
"k_vsum":
.Lk_vsum_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	sub	rsp, 8
.Lk_vsum_block0:
	# v0 = symbol_addr @types
	lea	rsi, [rip + "types"]
	# v1 = iconst.i32 1
	mov	edi, 1
	# v2 = fconst.f64 2.5
	movsd	xmm0, qword ptr [rip + ".Lk_vsum_f64_4004000000000000"]
	# v3 = iconst.i64 3
	mov	r8d, 3
	# v4 = iconst.i32 -4
	mov	r9d, 4294967292
	# v5 = fconst.f64 0.25
	movsd	xmm1, qword ptr [rip + ".Lk_vsum_f64_3fd0000000000000"]
	# v6 = fconst.f64 -1.0
	movsd	xmm2, qword ptr [rip + ".Lk_vsum_f64_bff0000000000000"]
	# v7 = symbol_addr @c_vsum
	mov	rbx, qword ptr [rip + "c_vsum"@GOTPCREL]
	# v8 = call_indirect v7(v0, v1, v2, v3, v0, v4, v5, v6) : (ptr, ...) -> i64 cc(c)
	mov	rdx, r8
	mov	rcx, rsi
	mov	r8, r9
	mov	r10, rbx
	movq	xmm14, rdi
	mov	rdi, rsi
	movq	rsi, xmm14
	mov	eax, 3
	call	r10
	mov	rsi, rax
	# return v8
	mov	rax, rsi
	lea	rsp, [rbp + -8]
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_vsum_end:
	.cfi_endproc
	.size "k_vsum", .-"k_vsum"
	.p2align	3
.Lk_vsum_f64_3fd0000000000000:
	.byte	0, 0, 0, 0, 0, 0, 208, 63
.Lk_vsum_f64_4004000000000000:
	.byte	0, 0, 0, 0, 0, 0, 4, 64
.Lk_vsum_f64_bff0000000000000:
	.byte	0, 0, 0, 0, 0, 0, 240, 191
	.section	".text","ax",@progbits
	.globl "k_vtail"
	.p2align	4
	.type	"k_vtail",@function
"k_vtail":
.Lk_vtail_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	sub	rsp, 48
.Lk_vtail_block0:
	# v0 = iconst.i64 1
	mov	esi, 1
	# v1 = iconst.i32 -9
	mov	edi, 4294967287
	# v2 = iconst.i64 100
	mov	r8d, 100
	# v3 = fconst.f64 0.5
	movsd	xmm0, qword ptr [rip + ".Lk_vtail_f64_3fe0000000000000"]
	# v4 = iconst.i32 3
	mov	r9d, 3
	# v5 = call @c_vtail(v0, v0, v0, v0, v0, v0, v0, v0, v1, v2, v3, v4)
	mov	qword ptr [rsp], rsi
	mov	qword ptr [rsp + 8], rsi
	mov	qword ptr [rsp + 16], rdi
	mov	qword ptr [rsp + 24], r8
	mov	qword ptr [rsp + 32], r9
	mov	rdi, rsi
	mov	rdx, rsi
	mov	rcx, rsi
	mov	r8, rsi
	mov	r9, rsi
	mov	eax, 1
	call	"c_vtail"@PLT
	mov	rsi, rax
	# return v5
	mov	rax, rsi
	mov	rsp, rbp
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_vtail_end:
	.cfi_endproc
	.size "k_vtail", .-"k_vtail"
	.p2align	3
.Lk_vtail_f64_3fe0000000000000:
	.byte	0, 0, 0, 0, 0, 0, 224, 63
	.section	".text","ax",@progbits
	.globl "k_small"
	.p2align	4
	.type	"k_small",@function
"k_small":
.Lk_small_begin:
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
	mov	rsi, qword ptr [rbp + 24]
	mov	rdi, qword ptr [rbp + 32]
	mov	r8, qword ptr [rbp + 40]
	mov	r9, qword ptr [rbp + 48]
	mov	rbx, qword ptr [rbp + 56]
.Lk_small_block0:
	# v12 = sext.i64 v8
	movsx	rdi, dil
	# v13 = sext.i64 v9
	movsx	r8, r8w
	# v14 = iconst.i64 10
	# v15 = imul v13, v14
	imul	r8, r8, 10
	# v16 = sext.i64 v10
	movsx	r9, r9b
	# v17 = iconst.i64 1000
	# v18 = imul v16, v17
	imul	r9, r9, 1000
	# v19 = sext.i64 v11
	movsxd	rbx, ebx
	# v20 = iconst.i64 100000
	# v21 = imul v19, v20
	imul	rbx, rbx, 100000
	# v22 = iadd v12, v15
	add	rdi, r8
	# v23 = iadd v22, v18
	add	rdi, r9
	# v24 = iadd v23, v21
	add	rdi, rbx
	# v25 = iadd v24, v7
	add	rsi, rdi
	# return v25
	mov	rax, rsi
	lea	rsp, [rbp + -16]
	pop	r12
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_small_end:
	.cfi_endproc
	.size "k_small", .-"k_small"
	.section	".text","ax",@progbits
	.globl "k_call_small"
	.p2align	4
	.type	"k_call_small",@function
"k_call_small":
.Lk_call_small_begin:
	.cfi_startproc
	push	rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	mov	rbp, rsp
	.cfi_def_cfa_register 6
	push	rbx
	.cfi_offset 3, -24
	sub	rsp, 56
	mov	rsi, rdi
.Lk_call_small_block0:
	# v1 = iconst.i8 -3
	mov	edi, 253
	# v2 = iconst.i16 -300
	mov	r8d, 65236
	# v3 = iconst.i8 5
	mov	r9d, 5
	# v4 = trunc.i32 v0
	mov	rbx, rsi
	# v5 = call @k_small(v0, v0, v0, v0, v0, v0, v0, v0, v1, v2, v3, v4)
	mov	qword ptr [rsp], rsi
	mov	qword ptr [rsp + 8], rsi
	mov	qword ptr [rsp + 16], rdi
	mov	qword ptr [rsp + 24], r8
	mov	qword ptr [rsp + 32], r9
	mov	qword ptr [rsp + 40], rbx
	mov	rdi, rsi
	mov	rdx, rsi
	mov	rcx, rsi
	mov	r8, rsi
	mov	r9, rsi
	call	"k_small"
	mov	rsi, rax
	# return v5
	mov	rax, rsi
	lea	rsp, [rbp + -8]
	pop	rbx
	pop	rbp
	.cfi_def_cfa 7, 8
	ret
.Lk_call_small_end:
	.cfi_endproc
	.size "k_call_small", .-"k_call_small"
	.section	".rodata","a",@progbits
	.globl "fmt"
	.type	"fmt",@object
	.size "fmt", 40
	.p2align	0
"fmt":
	.byte	37, 100, 32, 37, 46, 51, 102, 32, 37, 115, 32, 37, 108, 100, 32, 37, 100, 32, 37, 100, 32, 37, 100, 32, 37, 100, 32, 37, 100, 32, 37, 100, 32, 37, 100, 32, 37, 100, 10, 0
	.section	".rodata","a",@progbits
	.globl "plain"
	.type	"plain",@object
	.size "plain", 14
	.p2align	0
"plain":
	.byte	110, 111, 32, 97, 114, 103, 117, 109, 101, 110, 116, 115, 10, 0
	.section	".rodata","a",@progbits
	.globl "hi"
	.type	"hi",@object
	.size "hi", 3
	.p2align	0
"hi":
	.byte	104, 105, 0
	.section	".rodata","a",@progbits
	.globl "types"
	.type	"types",@object
	.size "types", 8
	.p2align	0
"types":
	.byte	105, 100, 108, 112, 105, 100, 100, 0
	.section	".note.GNU-stack","",@progbits
