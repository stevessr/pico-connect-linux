// Hand-written PTX: one lane handles 4x2 RGB pixels and writes two Y words
// and one interleaved UV word. The launch uses 32x4 threads (one warp per row).
// RGBX/BGRX byte order is selected by the coefficients, alpha is ignored.
// Full-range BT.709 integer approximation. Active width is divisible by 4.
R"ptx(
.version 7.8
.target sm_89
.address_size 64

.visible .entry pico_ada_rgb_to_nv12(
    .param .u64 src,
    .param .u64 dst,
    .param .u32 active_width,
    .param .u32 coded_width,
    .param .u32 height,
    .param .u32 src_pitch,
    .param .u32 dst_pitch,
    .param .u32 is_rgb,
    .param .u32 invert_y
)
{
    .reg .pred %p<6>;
    .reg .b32 %r<64>;
    .reg .b64 %rd<12>;

    ld.param.u64 %rd0, [src];
    ld.param.u64 %rd1, [dst];
    ld.param.u32 %r0, [active_width];
    ld.param.u32 %r1, [coded_width];
    ld.param.u32 %r2, [height];
    ld.param.u32 %r3, [src_pitch];
    ld.param.u32 %r4, [dst_pitch];
    ld.param.u32 %r5, [is_rgb];
    ld.param.u32 %r6, [invert_y];

    mov.u32 %r7, %ctaid.x;
    mov.u32 %r8, %tid.x;
    mad.lo.u32 %r9, %r7, 32, %r8;
    shl.b32 %r10, %r9, 2;
    mov.u32 %r7, %ctaid.y;
    mov.u32 %r8, %tid.y;
    mad.lo.u32 %r11, %r7, 4, %r8;
    shl.b32 %r12, %r11, 1;
    setp.ge.u32 %p0, %r10, %r1;
    setp.ge.u32 %p1, %r12, %r2;
    or.pred %p0, %p0, %p1;
    @%p0 bra DONE;

    // Default padded area: full range black Y=0, U=V=128.
    mov.b32 %r30, 0;
    mov.b32 %r31, 0;
    mov.b32 %r32, 0x80808080;
    setp.ge.u32 %p2, %r10, %r0;
    @%p2 bra STORE;

    // Source pitch and active width are 16-byte aligned by the caller.
    add.u32 %r13, %r12, 1;
    mov.u32 %r14, %r12;
    setp.ne.u32 %p3, %r6, 0;
    @!%p3 bra ROWS;
    sub.u32 %r15, %r2, 1;
    sub.u32 %r14, %r15, %r12;
    sub.u32 %r13, %r15, %r13;
ROWS:
    mul.wide.u32 %rd2, %r14, %r3;
    mul.wide.u32 %rd3, %r13, %r3;
    mul.wide.u32 %rd4, %r10, 4;
    add.u64 %rd2, %rd2, %rd4;
    add.u64 %rd3, %rd3, %rd4;
    add.u64 %rd2, %rd0, %rd2;
    add.u64 %rd3, %rd0, %rd3;
    ld.global.v4.u32 {%r16, %r17, %r18, %r19}, [%rd2];
    ld.global.v4.u32 {%r20, %r21, %r22, %r23}, [%rd3];

    // Y coefficients 54 R + 183 G + 19 B, scale 256.
    // U coefficients -15 R -49 G +64 B; V 64 R -58 G -6 B.
    // Chroma is averaged over 2x2 pixels and scaled by 128.
    and.b32 %r27, %r5, 1;
    setp.ne.u32 %p4, %r27, 0;
    selp.b32 %r24, 0x0013b736, 0x0036b713, %p4;
    selp.b32 %r25, 0x0040cff1, 0x00f1cf40, %p4;
    selp.b32 %r26, 0x00fac640, 0x0040c6fa, %p4;
    dp4a.u32.u32 %r40, %r16, %r24, 128;
    shr.u32 %r40, %r40, 8;
    or.b32 %r30, %r30, %r40;
    dp4a.u32.u32 %r41, %r17, %r24, 128;
    shr.u32 %r41, %r41, 8;
    shl.b32 %r41, %r41, 8;
    or.b32 %r30, %r30, %r41;
    dp4a.u32.u32 %r42, %r18, %r24, 128;
    shr.u32 %r42, %r42, 8;
    shl.b32 %r42, %r42, 16;
    or.b32 %r30, %r30, %r42;
    dp4a.u32.u32 %r43, %r19, %r24, 128;
    shr.u32 %r43, %r43, 8;
    shl.b32 %r43, %r43, 24;
    or.b32 %r30, %r30, %r43;
    dp4a.u32.u32 %r44, %r20, %r24, 128;
    shr.u32 %r44, %r44, 8;
    or.b32 %r31, %r31, %r44;
    dp4a.u32.u32 %r45, %r21, %r24, 128;
    shr.u32 %r45, %r45, 8;
    shl.b32 %r45, %r45, 8;
    or.b32 %r31, %r31, %r45;
    dp4a.u32.u32 %r46, %r22, %r24, 128;
    shr.u32 %r46, %r46, 8;
    shl.b32 %r46, %r46, 16;
    or.b32 %r31, %r31, %r46;
    dp4a.u32.u32 %r47, %r23, %r24, 128;
    shr.u32 %r47, %r47, 8;
    shl.b32 %r47, %r47, 24;
    or.b32 %r31, %r31, %r47;
    mov.s32 %r48, 0;
    dp4a.u32.s32 %r48, %r16, %r25, %r48;
    dp4a.u32.s32 %r48, %r17, %r25, %r48;
    dp4a.u32.s32 %r48, %r20, %r25, %r48;
    dp4a.u32.s32 %r48, %r21, %r25, %r48;
    add.s32 %r48, %r48, 256;
    shr.s32 %r48, %r48, 9;
    add.s32 %r48, %r48, 128;
    max.s32 %r48, %r48, 0;
    min.s32 %r48, %r48, 255;
    mov.s32 %r49, 0;
    dp4a.u32.s32 %r49, %r16, %r26, %r49;
    dp4a.u32.s32 %r49, %r17, %r26, %r49;
    dp4a.u32.s32 %r49, %r20, %r26, %r49;
    dp4a.u32.s32 %r49, %r21, %r26, %r49;
    add.s32 %r49, %r49, 256;
    shr.s32 %r49, %r49, 9;
    add.s32 %r49, %r49, 128;
    max.s32 %r49, %r49, 0;
    min.s32 %r49, %r49, 255;
    shl.b32 %r49, %r49, 8;
    mov.s32 %r50, 0;
    dp4a.u32.s32 %r50, %r18, %r25, %r50;
    dp4a.u32.s32 %r50, %r19, %r25, %r50;
    dp4a.u32.s32 %r50, %r22, %r25, %r50;
    dp4a.u32.s32 %r50, %r23, %r25, %r50;
    add.s32 %r50, %r50, 256;
    shr.s32 %r50, %r50, 9;
    add.s32 %r50, %r50, 128;
    max.s32 %r50, %r50, 0;
    min.s32 %r50, %r50, 255;
    shl.b32 %r50, %r50, 16;
    mov.s32 %r51, 0;
    dp4a.u32.s32 %r51, %r18, %r26, %r51;
    dp4a.u32.s32 %r51, %r19, %r26, %r51;
    dp4a.u32.s32 %r51, %r22, %r26, %r51;
    dp4a.u32.s32 %r51, %r23, %r26, %r51;
    add.s32 %r51, %r51, 256;
    shr.s32 %r51, %r51, 9;
    add.s32 %r51, %r51, 128;
    max.s32 %r51, %r51, 0;
    min.s32 %r51, %r51, 255;
    shl.b32 %r51, %r51, 24;
    or.b32 %r32, %r48, %r49;
    or.b32 %r32, %r32, %r50;
    or.b32 %r32, %r32, %r51;

STORE:
    // Output-range flag bit 1. All padding also gets legal black (16).
    and.b32 %r27, %r5, 2;
    setp.eq.u32 %p5, %r27, 0;
    @%p5 bra WRITE_WORDS;
    mov.b32 %r33, 0;
    bfe.u32 %r34, %r30, 0, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r30, 8, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 8;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r30, 16, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r30, 24, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 24;
    or.b32 %r33, %r33, %r34;
    mov.b32 %r30, %r33;
    mov.b32 %r33, 0;
    bfe.u32 %r34, %r31, 0, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r31, 8, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 8;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r31, 16, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r31, 24, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 24;
    or.b32 %r33, %r33, %r34;
    mov.b32 %r31, %r33;
    mov.b32 %r33, 0;
    bfe.u32 %r34, %r32, 0, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r32, 8, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    shl.b32 %r34, %r34, 8;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r32, 16, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    shl.b32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r32, 24, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    shl.b32 %r34, %r34, 24;
    or.b32 %r33, %r33, %r34;
    mov.b32 %r32, %r33;
WRITE_WORDS:
    mul.wide.u32 %rd5, %r12, %r4;
    cvt.u64.u32 %rd6, %r10;
    cvt.u64.u32 %rd7, %r4;
    add.u64 %rd5, %rd5, %rd6;
    add.u64 %rd5, %rd1, %rd5;
    add.u64 %rd8, %rd5, %rd7;
    st.global.u32 [%rd5], %r30;
    st.global.u32 [%rd8], %r31;
    mul.wide.u32 %rd9, %r2, %r4;
    mul.wide.u32 %rd10, %r11, %r4;
    add.u64 %rd9, %rd9, %rd10;
    add.u64 %rd9, %rd9, %rd6;
    add.u64 %rd9, %rd1, %rd9;
    st.global.u32 [%rd9], %r32;
DONE:
    ret;
}

// Rotation/reflection path. Same NV12 packing and coefficients as vector path.
.visible .entry pico_ada_affine_to_nv12(
    .param .u64 src,
    .param .u64 dst,
    .param .u32 active_width,
    .param .u32 coded_width,
    .param .u32 height,
    .param .u32 src_pitch,
    .param .u32 dst_pitch,
    .param .u32 is_rgb,
    .param .u32 invert_y,
    .param .s32 origin,
    .param .s32 step_x,
    .param .s32 step_y
)
{
    .reg .pred %p<6>;
    .reg .b32 %r<72>;
    .reg .b64 %rd<14>;

    ld.param.u64 %rd0, [src];
    ld.param.u64 %rd1, [dst];
    ld.param.u32 %r0, [active_width];
    ld.param.u32 %r1, [coded_width];
    ld.param.u32 %r2, [height];
    ld.param.u32 %r3, [src_pitch];
    ld.param.u32 %r4, [dst_pitch];
    ld.param.u32 %r5, [is_rgb];
    ld.param.u32 %r6, [invert_y];

    mov.u32 %r7, %ctaid.x;
    mov.u32 %r8, %tid.x;
    mad.lo.u32 %r9, %r7, 32, %r8;
    shl.b32 %r10, %r9, 2;
    mov.u32 %r7, %ctaid.y;
    mov.u32 %r8, %tid.y;
    mad.lo.u32 %r11, %r7, 4, %r8;
    shl.b32 %r12, %r11, 1;
    setp.ge.u32 %p0, %r10, %r1;
    setp.ge.u32 %p1, %r12, %r2;
    or.pred %p0, %p0, %p1;
    @%p0 bra DONE;

    // Default padded area: full range black Y=0, U=V=128.
    mov.b32 %r30, 0;
    mov.b32 %r31, 0;
    mov.b32 %r32, 0x80808080;
    setp.ge.u32 %p2, %r10, %r0;
    @%p2 bra STORE;

    // Exact affine mapping, evaluated on the CPU for all eight wl_output
    // transforms. Signed byte steps allow rotations/reflections without a
    // branch per pixel. Bounds established before launch.
    ld.param.s32 %r60, [origin];
    ld.param.s32 %r61, [step_x];
    ld.param.s32 %r62, [step_y];
    mad.lo.s32 %r63, %r10, %r61, %r60;
    mad.lo.s32 %r63, %r12, %r62, %r63;
    add.s32 %r64, %r63, %r62;
    cvt.u64.u32 %rd12, %r63;
    add.u64 %rd13, %rd0, %rd12;
    ld.global.u32 %r16, [%rd13];
    add.s32 %r63, %r63, %r61;
    cvt.u64.u32 %rd12, %r63;
    add.u64 %rd13, %rd0, %rd12;
    ld.global.u32 %r17, [%rd13];
    add.s32 %r63, %r63, %r61;
    cvt.u64.u32 %rd12, %r63;
    add.u64 %rd13, %rd0, %rd12;
    ld.global.u32 %r18, [%rd13];
    add.s32 %r63, %r63, %r61;
    cvt.u64.u32 %rd12, %r63;
    add.u64 %rd13, %rd0, %rd12;
    ld.global.u32 %r19, [%rd13];
    cvt.u64.u32 %rd12, %r64;
    add.u64 %rd13, %rd0, %rd12;
    ld.global.u32 %r20, [%rd13];
    add.s32 %r64, %r64, %r61;
    cvt.u64.u32 %rd12, %r64;
    add.u64 %rd13, %rd0, %rd12;
    ld.global.u32 %r21, [%rd13];
    add.s32 %r64, %r64, %r61;
    cvt.u64.u32 %rd12, %r64;
    add.u64 %rd13, %rd0, %rd12;
    ld.global.u32 %r22, [%rd13];
    add.s32 %r64, %r64, %r61;
    cvt.u64.u32 %rd12, %r64;
    add.u64 %rd13, %rd0, %rd12;
    ld.global.u32 %r23, [%rd13];

    // Y coefficients 54 R + 183 G + 19 B, scale 256.
    // U coefficients -15 R -49 G +64 B; V 64 R -58 G -6 B.
    // Chroma is averaged over 2x2 pixels and scaled by 128.
    and.b32 %r27, %r5, 1;
    setp.ne.u32 %p4, %r27, 0;
    selp.b32 %r24, 0x0013b736, 0x0036b713, %p4;
    selp.b32 %r25, 0x0040cff1, 0x00f1cf40, %p4;
    selp.b32 %r26, 0x00fac640, 0x0040c6fa, %p4;
    dp4a.u32.u32 %r40, %r16, %r24, 128;
    shr.u32 %r40, %r40, 8;
    or.b32 %r30, %r30, %r40;
    dp4a.u32.u32 %r41, %r17, %r24, 128;
    shr.u32 %r41, %r41, 8;
    shl.b32 %r41, %r41, 8;
    or.b32 %r30, %r30, %r41;
    dp4a.u32.u32 %r42, %r18, %r24, 128;
    shr.u32 %r42, %r42, 8;
    shl.b32 %r42, %r42, 16;
    or.b32 %r30, %r30, %r42;
    dp4a.u32.u32 %r43, %r19, %r24, 128;
    shr.u32 %r43, %r43, 8;
    shl.b32 %r43, %r43, 24;
    or.b32 %r30, %r30, %r43;
    dp4a.u32.u32 %r44, %r20, %r24, 128;
    shr.u32 %r44, %r44, 8;
    or.b32 %r31, %r31, %r44;
    dp4a.u32.u32 %r45, %r21, %r24, 128;
    shr.u32 %r45, %r45, 8;
    shl.b32 %r45, %r45, 8;
    or.b32 %r31, %r31, %r45;
    dp4a.u32.u32 %r46, %r22, %r24, 128;
    shr.u32 %r46, %r46, 8;
    shl.b32 %r46, %r46, 16;
    or.b32 %r31, %r31, %r46;
    dp4a.u32.u32 %r47, %r23, %r24, 128;
    shr.u32 %r47, %r47, 8;
    shl.b32 %r47, %r47, 24;
    or.b32 %r31, %r31, %r47;
    mov.s32 %r48, 0;
    dp4a.u32.s32 %r48, %r16, %r25, %r48;
    dp4a.u32.s32 %r48, %r17, %r25, %r48;
    dp4a.u32.s32 %r48, %r20, %r25, %r48;
    dp4a.u32.s32 %r48, %r21, %r25, %r48;
    add.s32 %r48, %r48, 256;
    shr.s32 %r48, %r48, 9;
    add.s32 %r48, %r48, 128;
    max.s32 %r48, %r48, 0;
    min.s32 %r48, %r48, 255;
    mov.s32 %r49, 0;
    dp4a.u32.s32 %r49, %r16, %r26, %r49;
    dp4a.u32.s32 %r49, %r17, %r26, %r49;
    dp4a.u32.s32 %r49, %r20, %r26, %r49;
    dp4a.u32.s32 %r49, %r21, %r26, %r49;
    add.s32 %r49, %r49, 256;
    shr.s32 %r49, %r49, 9;
    add.s32 %r49, %r49, 128;
    max.s32 %r49, %r49, 0;
    min.s32 %r49, %r49, 255;
    shl.b32 %r49, %r49, 8;
    mov.s32 %r50, 0;
    dp4a.u32.s32 %r50, %r18, %r25, %r50;
    dp4a.u32.s32 %r50, %r19, %r25, %r50;
    dp4a.u32.s32 %r50, %r22, %r25, %r50;
    dp4a.u32.s32 %r50, %r23, %r25, %r50;
    add.s32 %r50, %r50, 256;
    shr.s32 %r50, %r50, 9;
    add.s32 %r50, %r50, 128;
    max.s32 %r50, %r50, 0;
    min.s32 %r50, %r50, 255;
    shl.b32 %r50, %r50, 16;
    mov.s32 %r51, 0;
    dp4a.u32.s32 %r51, %r18, %r26, %r51;
    dp4a.u32.s32 %r51, %r19, %r26, %r51;
    dp4a.u32.s32 %r51, %r22, %r26, %r51;
    dp4a.u32.s32 %r51, %r23, %r26, %r51;
    add.s32 %r51, %r51, 256;
    shr.s32 %r51, %r51, 9;
    add.s32 %r51, %r51, 128;
    max.s32 %r51, %r51, 0;
    min.s32 %r51, %r51, 255;
    shl.b32 %r51, %r51, 24;
    or.b32 %r32, %r48, %r49;
    or.b32 %r32, %r32, %r50;
    or.b32 %r32, %r32, %r51;

STORE:
    // Output-range flag bit 1. All padding also gets legal black (16).
    and.b32 %r27, %r5, 2;
    setp.eq.u32 %p5, %r27, 0;
    @%p5 bra WRITE_WORDS;
    mov.b32 %r33, 0;
    bfe.u32 %r34, %r30, 0, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r30, 8, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 8;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r30, 16, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r30, 24, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 24;
    or.b32 %r33, %r33, %r34;
    mov.b32 %r30, %r33;
    mov.b32 %r33, 0;
    bfe.u32 %r34, %r31, 0, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r31, 8, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 8;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r31, 16, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r31, 24, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 24;
    or.b32 %r33, %r33, %r34;
    mov.b32 %r31, %r33;
    mov.b32 %r33, 0;
    bfe.u32 %r34, %r32, 0, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r32, 8, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    shl.b32 %r34, %r34, 8;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r32, 16, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    shl.b32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r32, 24, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    shl.b32 %r34, %r34, 24;
    or.b32 %r33, %r33, %r34;
    mov.b32 %r32, %r33;
WRITE_WORDS:
    mul.wide.u32 %rd5, %r12, %r4;
    cvt.u64.u32 %rd6, %r10;
    cvt.u64.u32 %rd7, %r4;
    add.u64 %rd5, %rd5, %rd6;
    add.u64 %rd5, %rd1, %rd5;
    add.u64 %rd8, %rd5, %rd7;
    st.global.u32 [%rd5], %r30;
    st.global.u32 [%rd8], %r31;
    mul.wide.u32 %rd9, %r2, %r4;
    mul.wide.u32 %rd10, %r11, %r4;
    add.u64 %rd9, %rd9, %rd10;
    add.u64 %rd9, %rd9, %rd6;
    add.u64 %rd9, %rd1, %rd9;
    st.global.u32 [%rd9], %r32;
DONE:
    ret;
}

// Bilinear sampling at pixel centers in logical (already rotated) coordinates.
// Clamp before converting to integer addresses. Interpolate three channels,
// not alpha, with FP32 FMA; only final RGB values are rounded.
.func (.param .b32 result) bilinear_rgb(
    .param .b64 base, .param .b32 x, .param .b32 y,
    .param .b32 lw, .param .b32 lh,
    .param .b32 scale_x, .param .b32 scale_y,
    .param .b32 origin, .param .b32 dx, .param .b32 dy
)
{
    .reg .b32 %r<36>;
    .reg .b64 %rd<6>;
    .reg .f32 %f<24>;
    ld.param.u64 %rd0, [base];
    ld.param.u32 %r0, [x];
    ld.param.u32 %r1, [y];
    ld.param.u32 %r2, [lw];
    ld.param.u32 %r3, [lh];
    ld.param.f32 %f0, [scale_x];
    ld.param.f32 %f1, [scale_y];
    ld.param.s32 %r4, [origin];
    ld.param.s32 %r5, [dx];
    ld.param.s32 %r6, [dy];
    cvt.rn.f32.u32 %f2, %r0;
    cvt.rn.f32.u32 %f3, %r1;
    add.f32 %f2, %f2, 0f3F000000;
    add.f32 %f3, %f3, 0f3F000000;
    fma.rn.f32 %f2, %f2, %f0, 0fBF000000;
    fma.rn.f32 %f3, %f3, %f1, 0fBF000000;
    sub.u32 %r7, %r2, 1;
    sub.u32 %r8, %r3, 1;
    cvt.rn.f32.u32 %f4, %r7;
    cvt.rn.f32.u32 %f5, %r8;
    max.f32 %f2, %f2, 0f00000000;
    max.f32 %f3, %f3, 0f00000000;
    min.f32 %f2, %f2, %f4;
    min.f32 %f3, %f3, %f5;
    cvt.rmi.u32.f32 %r9, %f2;
    cvt.rmi.u32.f32 %r10, %f3;
    cvt.rn.f32.u32 %f6, %r9;
    cvt.rn.f32.u32 %f7, %r10;
    sub.f32 %f8, %f2, %f6;
    sub.f32 %f9, %f3, %f7;
    add.u32 %r11, %r9, 1;
    add.u32 %r12, %r10, 1;
    min.u32 %r11, %r11, %r7;
    min.u32 %r12, %r12, %r8;
    mad.lo.s32 %r13, %r9, %r5, %r4;
    mad.lo.s32 %r14, %r11, %r5, %r4;
    mad.lo.s32 %r15, %r10, %r6, %r13;
    mad.lo.s32 %r16, %r10, %r6, %r14;
    mad.lo.s32 %r17, %r12, %r6, %r13;
    mad.lo.s32 %r18, %r12, %r6, %r14;
    cvt.u64.u32 %rd1, %r15;
    add.u64 %rd1, %rd0, %rd1;
    ld.global.u32 %r19, [%rd1];
    cvt.u64.u32 %rd2, %r16;
    add.u64 %rd2, %rd0, %rd2;
    ld.global.u32 %r20, [%rd2];
    cvt.u64.u32 %rd3, %r17;
    add.u64 %rd3, %rd0, %rd3;
    ld.global.u32 %r21, [%rd3];
    cvt.u64.u32 %rd4, %r18;
    add.u64 %rd4, %rd0, %rd4;
    ld.global.u32 %r22, [%rd4];
    mov.u32 %r30, 0;
    bfe.u32 %r23, %r19, 0, 8;
    cvt.rn.f32.u32 %f10, %r23;
    bfe.u32 %r24, %r20, 0, 8;
    cvt.rn.f32.u32 %f11, %r24;
    bfe.u32 %r25, %r21, 0, 8;
    cvt.rn.f32.u32 %f12, %r25;
    bfe.u32 %r26, %r22, 0, 8;
    cvt.rn.f32.u32 %f13, %r26;
    sub.f32 %f14, %f11, %f10;
    sub.f32 %f15, %f13, %f12;
    fma.rn.f32 %f16, %f14, %f8, %f10;
    fma.rn.f32 %f17, %f15, %f8, %f12;
    sub.f32 %f18, %f17, %f16;
    fma.rn.f32 %f19, %f18, %f9, %f16;
    cvt.rni.u32.f32 %r27, %f19;
    shl.b32 %r27, %r27, 0;
    or.b32 %r30, %r30, %r27;
    bfe.u32 %r23, %r19, 8, 8;
    cvt.rn.f32.u32 %f10, %r23;
    bfe.u32 %r24, %r20, 8, 8;
    cvt.rn.f32.u32 %f11, %r24;
    bfe.u32 %r25, %r21, 8, 8;
    cvt.rn.f32.u32 %f12, %r25;
    bfe.u32 %r26, %r22, 8, 8;
    cvt.rn.f32.u32 %f13, %r26;
    sub.f32 %f14, %f11, %f10;
    sub.f32 %f15, %f13, %f12;
    fma.rn.f32 %f16, %f14, %f8, %f10;
    fma.rn.f32 %f17, %f15, %f8, %f12;
    sub.f32 %f18, %f17, %f16;
    fma.rn.f32 %f19, %f18, %f9, %f16;
    cvt.rni.u32.f32 %r27, %f19;
    shl.b32 %r27, %r27, 8;
    or.b32 %r30, %r30, %r27;
    bfe.u32 %r23, %r19, 16, 8;
    cvt.rn.f32.u32 %f10, %r23;
    bfe.u32 %r24, %r20, 16, 8;
    cvt.rn.f32.u32 %f11, %r24;
    bfe.u32 %r25, %r21, 16, 8;
    cvt.rn.f32.u32 %f12, %r25;
    bfe.u32 %r26, %r22, 16, 8;
    cvt.rn.f32.u32 %f13, %r26;
    sub.f32 %f14, %f11, %f10;
    sub.f32 %f15, %f13, %f12;
    fma.rn.f32 %f16, %f14, %f8, %f10;
    fma.rn.f32 %f17, %f15, %f8, %f12;
    sub.f32 %f18, %f17, %f16;
    fma.rn.f32 %f19, %f18, %f9, %f16;
    cvt.rni.u32.f32 %r27, %f19;
    shl.b32 %r27, %r27, 16;
    or.b32 %r30, %r30, %r27;
    st.param.b32 [result], %r30;
    ret;
}

.visible .entry pico_ada_scale_to_nv12(
    .param .u64 src,
    .param .u64 dst,
    .param .u32 active_width,
    .param .u32 coded_width,
    .param .u32 height,
    .param .u32 src_pitch,
    .param .u32 dst_pitch,
    .param .u32 is_rgb,
    .param .u32 invert_y,
    .param .s32 origin,
    .param .s32 step_x,
    .param .s32 step_y,
    .param .u32 logical_w,
    .param .u32 logical_h,
    .param .f32 scale_x,
    .param .f32 scale_y
)
{
    .reg .pred %p<6>;
    .reg .b32 %r<80>;
    .reg .f32 %f<4>;
    .reg .b64 %rd<14>;

    ld.param.u64 %rd0, [src];
    ld.param.u64 %rd1, [dst];
    ld.param.u32 %r0, [active_width];
    ld.param.u32 %r1, [coded_width];
    ld.param.u32 %r2, [height];
    ld.param.u32 %r3, [src_pitch];
    ld.param.u32 %r4, [dst_pitch];
    ld.param.u32 %r5, [is_rgb];
    ld.param.u32 %r6, [invert_y];

    mov.u32 %r7, %ctaid.x;
    mov.u32 %r8, %tid.x;
    mad.lo.u32 %r9, %r7, 32, %r8;
    shl.b32 %r10, %r9, 2;
    mov.u32 %r7, %ctaid.y;
    mov.u32 %r8, %tid.y;
    mad.lo.u32 %r11, %r7, 4, %r8;
    shl.b32 %r12, %r11, 1;
    setp.ge.u32 %p0, %r10, %r1;
    setp.ge.u32 %p1, %r12, %r2;
    or.pred %p0, %p0, %p1;
    @%p0 bra DONE;

    // Default padded area: full range black Y=0, U=V=128.
    mov.b32 %r30, 0;
    mov.b32 %r31, 0;
    mov.b32 %r32, 0x80808080;
    setp.ge.u32 %p2, %r10, %r0;
    @%p2 bra STORE;

    ld.param.s32 %r60, [origin];
    ld.param.s32 %r61, [step_x];
    ld.param.s32 %r62, [step_y];
    ld.param.u32 %r65, [logical_w];
    ld.param.u32 %r66, [logical_h];
    ld.param.f32 %f0, [scale_x];
    ld.param.f32 %f1, [scale_y];
    add.u32 %r67, %r10, 0;
    add.u32 %r68, %r12, 0;
    {
        .param .b64 a0;
        .param .b32 a1, a2, a3, a4, a5, a6, a7, a8, a9, out;
        st.param.b64 [a0], %rd0;
        st.param.b32 [a1], %r67;
        st.param.b32 [a2], %r68;
        st.param.b32 [a3], %r65;
        st.param.b32 [a4], %r66;
        st.param.f32 [a5], %f0;
        st.param.f32 [a6], %f1;
        st.param.b32 [a7], %r60;
        st.param.b32 [a8], %r61;
        st.param.b32 [a9], %r62;
        call.uni (out), bilinear_rgb, (a0,a1,a2,a3,a4,a5,a6,a7,a8,a9);
        ld.param.b32 %r16, [out];
    }
    add.u32 %r67, %r10, 1;
    add.u32 %r68, %r12, 0;
    {
        .param .b64 a0;
        .param .b32 a1, a2, a3, a4, a5, a6, a7, a8, a9, out;
        st.param.b64 [a0], %rd0;
        st.param.b32 [a1], %r67;
        st.param.b32 [a2], %r68;
        st.param.b32 [a3], %r65;
        st.param.b32 [a4], %r66;
        st.param.f32 [a5], %f0;
        st.param.f32 [a6], %f1;
        st.param.b32 [a7], %r60;
        st.param.b32 [a8], %r61;
        st.param.b32 [a9], %r62;
        call.uni (out), bilinear_rgb, (a0,a1,a2,a3,a4,a5,a6,a7,a8,a9);
        ld.param.b32 %r17, [out];
    }
    add.u32 %r67, %r10, 2;
    add.u32 %r68, %r12, 0;
    {
        .param .b64 a0;
        .param .b32 a1, a2, a3, a4, a5, a6, a7, a8, a9, out;
        st.param.b64 [a0], %rd0;
        st.param.b32 [a1], %r67;
        st.param.b32 [a2], %r68;
        st.param.b32 [a3], %r65;
        st.param.b32 [a4], %r66;
        st.param.f32 [a5], %f0;
        st.param.f32 [a6], %f1;
        st.param.b32 [a7], %r60;
        st.param.b32 [a8], %r61;
        st.param.b32 [a9], %r62;
        call.uni (out), bilinear_rgb, (a0,a1,a2,a3,a4,a5,a6,a7,a8,a9);
        ld.param.b32 %r18, [out];
    }
    add.u32 %r67, %r10, 3;
    add.u32 %r68, %r12, 0;
    {
        .param .b64 a0;
        .param .b32 a1, a2, a3, a4, a5, a6, a7, a8, a9, out;
        st.param.b64 [a0], %rd0;
        st.param.b32 [a1], %r67;
        st.param.b32 [a2], %r68;
        st.param.b32 [a3], %r65;
        st.param.b32 [a4], %r66;
        st.param.f32 [a5], %f0;
        st.param.f32 [a6], %f1;
        st.param.b32 [a7], %r60;
        st.param.b32 [a8], %r61;
        st.param.b32 [a9], %r62;
        call.uni (out), bilinear_rgb, (a0,a1,a2,a3,a4,a5,a6,a7,a8,a9);
        ld.param.b32 %r19, [out];
    }
    add.u32 %r67, %r10, 0;
    add.u32 %r68, %r12, 1;
    {
        .param .b64 a0;
        .param .b32 a1, a2, a3, a4, a5, a6, a7, a8, a9, out;
        st.param.b64 [a0], %rd0;
        st.param.b32 [a1], %r67;
        st.param.b32 [a2], %r68;
        st.param.b32 [a3], %r65;
        st.param.b32 [a4], %r66;
        st.param.f32 [a5], %f0;
        st.param.f32 [a6], %f1;
        st.param.b32 [a7], %r60;
        st.param.b32 [a8], %r61;
        st.param.b32 [a9], %r62;
        call.uni (out), bilinear_rgb, (a0,a1,a2,a3,a4,a5,a6,a7,a8,a9);
        ld.param.b32 %r20, [out];
    }
    add.u32 %r67, %r10, 1;
    add.u32 %r68, %r12, 1;
    {
        .param .b64 a0;
        .param .b32 a1, a2, a3, a4, a5, a6, a7, a8, a9, out;
        st.param.b64 [a0], %rd0;
        st.param.b32 [a1], %r67;
        st.param.b32 [a2], %r68;
        st.param.b32 [a3], %r65;
        st.param.b32 [a4], %r66;
        st.param.f32 [a5], %f0;
        st.param.f32 [a6], %f1;
        st.param.b32 [a7], %r60;
        st.param.b32 [a8], %r61;
        st.param.b32 [a9], %r62;
        call.uni (out), bilinear_rgb, (a0,a1,a2,a3,a4,a5,a6,a7,a8,a9);
        ld.param.b32 %r21, [out];
    }
    add.u32 %r67, %r10, 2;
    add.u32 %r68, %r12, 1;
    {
        .param .b64 a0;
        .param .b32 a1, a2, a3, a4, a5, a6, a7, a8, a9, out;
        st.param.b64 [a0], %rd0;
        st.param.b32 [a1], %r67;
        st.param.b32 [a2], %r68;
        st.param.b32 [a3], %r65;
        st.param.b32 [a4], %r66;
        st.param.f32 [a5], %f0;
        st.param.f32 [a6], %f1;
        st.param.b32 [a7], %r60;
        st.param.b32 [a8], %r61;
        st.param.b32 [a9], %r62;
        call.uni (out), bilinear_rgb, (a0,a1,a2,a3,a4,a5,a6,a7,a8,a9);
        ld.param.b32 %r22, [out];
    }
    add.u32 %r67, %r10, 3;
    add.u32 %r68, %r12, 1;
    {
        .param .b64 a0;
        .param .b32 a1, a2, a3, a4, a5, a6, a7, a8, a9, out;
        st.param.b64 [a0], %rd0;
        st.param.b32 [a1], %r67;
        st.param.b32 [a2], %r68;
        st.param.b32 [a3], %r65;
        st.param.b32 [a4], %r66;
        st.param.f32 [a5], %f0;
        st.param.f32 [a6], %f1;
        st.param.b32 [a7], %r60;
        st.param.b32 [a8], %r61;
        st.param.b32 [a9], %r62;
        call.uni (out), bilinear_rgb, (a0,a1,a2,a3,a4,a5,a6,a7,a8,a9);
        ld.param.b32 %r23, [out];
    }

    // Y coefficients 54 R + 183 G + 19 B, scale 256.
    // U coefficients -15 R -49 G +64 B; V 64 R -58 G -6 B.
    // Chroma is averaged over 2x2 pixels and scaled by 128.
    and.b32 %r27, %r5, 1;
    setp.ne.u32 %p4, %r27, 0;
    selp.b32 %r24, 0x0013b736, 0x0036b713, %p4;
    selp.b32 %r25, 0x0040cff1, 0x00f1cf40, %p4;
    selp.b32 %r26, 0x00fac640, 0x0040c6fa, %p4;
    dp4a.u32.u32 %r40, %r16, %r24, 128;
    shr.u32 %r40, %r40, 8;
    or.b32 %r30, %r30, %r40;
    dp4a.u32.u32 %r41, %r17, %r24, 128;
    shr.u32 %r41, %r41, 8;
    shl.b32 %r41, %r41, 8;
    or.b32 %r30, %r30, %r41;
    dp4a.u32.u32 %r42, %r18, %r24, 128;
    shr.u32 %r42, %r42, 8;
    shl.b32 %r42, %r42, 16;
    or.b32 %r30, %r30, %r42;
    dp4a.u32.u32 %r43, %r19, %r24, 128;
    shr.u32 %r43, %r43, 8;
    shl.b32 %r43, %r43, 24;
    or.b32 %r30, %r30, %r43;
    dp4a.u32.u32 %r44, %r20, %r24, 128;
    shr.u32 %r44, %r44, 8;
    or.b32 %r31, %r31, %r44;
    dp4a.u32.u32 %r45, %r21, %r24, 128;
    shr.u32 %r45, %r45, 8;
    shl.b32 %r45, %r45, 8;
    or.b32 %r31, %r31, %r45;
    dp4a.u32.u32 %r46, %r22, %r24, 128;
    shr.u32 %r46, %r46, 8;
    shl.b32 %r46, %r46, 16;
    or.b32 %r31, %r31, %r46;
    dp4a.u32.u32 %r47, %r23, %r24, 128;
    shr.u32 %r47, %r47, 8;
    shl.b32 %r47, %r47, 24;
    or.b32 %r31, %r31, %r47;
    mov.s32 %r48, 0;
    dp4a.u32.s32 %r48, %r16, %r25, %r48;
    dp4a.u32.s32 %r48, %r17, %r25, %r48;
    dp4a.u32.s32 %r48, %r20, %r25, %r48;
    dp4a.u32.s32 %r48, %r21, %r25, %r48;
    add.s32 %r48, %r48, 256;
    shr.s32 %r48, %r48, 9;
    add.s32 %r48, %r48, 128;
    max.s32 %r48, %r48, 0;
    min.s32 %r48, %r48, 255;
    mov.s32 %r49, 0;
    dp4a.u32.s32 %r49, %r16, %r26, %r49;
    dp4a.u32.s32 %r49, %r17, %r26, %r49;
    dp4a.u32.s32 %r49, %r20, %r26, %r49;
    dp4a.u32.s32 %r49, %r21, %r26, %r49;
    add.s32 %r49, %r49, 256;
    shr.s32 %r49, %r49, 9;
    add.s32 %r49, %r49, 128;
    max.s32 %r49, %r49, 0;
    min.s32 %r49, %r49, 255;
    shl.b32 %r49, %r49, 8;
    mov.s32 %r50, 0;
    dp4a.u32.s32 %r50, %r18, %r25, %r50;
    dp4a.u32.s32 %r50, %r19, %r25, %r50;
    dp4a.u32.s32 %r50, %r22, %r25, %r50;
    dp4a.u32.s32 %r50, %r23, %r25, %r50;
    add.s32 %r50, %r50, 256;
    shr.s32 %r50, %r50, 9;
    add.s32 %r50, %r50, 128;
    max.s32 %r50, %r50, 0;
    min.s32 %r50, %r50, 255;
    shl.b32 %r50, %r50, 16;
    mov.s32 %r51, 0;
    dp4a.u32.s32 %r51, %r18, %r26, %r51;
    dp4a.u32.s32 %r51, %r19, %r26, %r51;
    dp4a.u32.s32 %r51, %r22, %r26, %r51;
    dp4a.u32.s32 %r51, %r23, %r26, %r51;
    add.s32 %r51, %r51, 256;
    shr.s32 %r51, %r51, 9;
    add.s32 %r51, %r51, 128;
    max.s32 %r51, %r51, 0;
    min.s32 %r51, %r51, 255;
    shl.b32 %r51, %r51, 24;
    or.b32 %r32, %r48, %r49;
    or.b32 %r32, %r32, %r50;
    or.b32 %r32, %r32, %r51;

STORE:
    // Output-range flag bit 1. All padding also gets legal black (16).
    and.b32 %r27, %r5, 2;
    setp.eq.u32 %p5, %r27, 0;
    @%p5 bra WRITE_WORDS;
    mov.b32 %r33, 0;
    bfe.u32 %r34, %r30, 0, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r30, 8, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 8;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r30, 16, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r30, 24, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 24;
    or.b32 %r33, %r33, %r34;
    mov.b32 %r30, %r33;
    mov.b32 %r33, 0;
    bfe.u32 %r34, %r31, 0, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r31, 8, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 8;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r31, 16, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r31, 24, 8;
    mad.lo.u32 %r34, %r34, 219, 128;
    shr.u32 %r35, %r34, 8;
    add.u32 %r34, %r34, %r35;
    shr.u32 %r34, %r34, 8;
    add.u32 %r34, %r34, 16;
    shl.b32 %r34, %r34, 24;
    or.b32 %r33, %r33, %r34;
    mov.b32 %r31, %r33;
    mov.b32 %r33, 0;
    bfe.u32 %r34, %r32, 0, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r32, 8, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    shl.b32 %r34, %r34, 8;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r32, 16, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    shl.b32 %r34, %r34, 16;
    or.b32 %r33, %r33, %r34;
    bfe.u32 %r34, %r32, 24, 8;
    // UV centered around 128; symmetric rounding.
    sub.s32 %r34, %r34, 128;
    abs.s32 %r35, %r34;
    mad.lo.u32 %r35, %r35, 224, 128;
    shr.u32 %r36, %r35, 8;
    add.u32 %r35, %r35, %r36;
    shr.u32 %r35, %r35, 8;
    setp.lt.s32 %p4, %r34, 0;
    neg.s32 %r36, %r35;
    selp.b32 %r34, %r36, %r35, %p4;
    add.s32 %r34, %r34, 128;
    shl.b32 %r34, %r34, 24;
    or.b32 %r33, %r33, %r34;
    mov.b32 %r32, %r33;
WRITE_WORDS:
    mul.wide.u32 %rd5, %r12, %r4;
    cvt.u64.u32 %rd6, %r10;
    cvt.u64.u32 %rd7, %r4;
    add.u64 %rd5, %rd5, %rd6;
    add.u64 %rd5, %rd1, %rd5;
    add.u64 %rd8, %rd5, %rd7;
    st.global.u32 [%rd5], %r30;
    st.global.u32 [%rd8], %r31;
    mul.wide.u32 %rd9, %r2, %r4;
    mul.wide.u32 %rd10, %r11, %r4;
    add.u64 %rd9, %rd9, %rd10;
    add.u64 %rd9, %rd9, %rd6;
    add.u64 %rd9, %rd1, %rd9;
    st.global.u32 [%rd9], %r32;
DONE:
    ret;
}
)ptx"
