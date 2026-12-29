.text
.globl home
home:
    movq %rsp, %rax
    andq $15, %rax
    cmpq $8, %rax
    jne .Lbad
    # Exercise the full 32 bytes of caller-provided home space.
    movq %rcx, 8(%rsp)
    movq %rdx, 16(%rsp)
    movq %r8, 24(%rsp)
    movq %r9, 32(%rsp)
    movq 8(%rsp), %rax
    addq 16(%rsp), %rax
    addq 24(%rsp), %rax
    addq 32(%rsp), %rax
    addq 40(%rsp), %rax
    retq
.Lbad:
    movq $-100, %rax
    retq

.globl check_preserved
.seh_proc check_preserved
check_preserved:
    pushq %rsi
    .seh_pushreg %rsi
    subq $64, %rsp
    .seh_stackalloc 64
    movaps %xmm6, 48(%rsp)
    .seh_savexmm %xmm6, 48
    .seh_endprologue
    # Forward the two stack arguments and leave the first four in place.
    movq 112(%rsp), %rax
    movq %rax, 32(%rsp)
    movq 120(%rsp), %rax
    movq %rax, 40(%rsp)
    movq $12345, %rsi
    pcmpeqd %xmm6, %xmm6
    callq trout_roundtrip
    pmovmskb %xmm6, %eax
    cmpq $12345, %rsi
    je .Lrestore
    xorl %eax, %eax
.Lrestore:
    movaps 48(%rsp), %xmm6
    addq $64, %rsp
    popq %rsi
    retq
.seh_endproc
