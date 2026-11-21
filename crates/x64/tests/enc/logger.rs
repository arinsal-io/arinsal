use arinsal_x64::buf::CodeBuffer;
use arinsal_x64::enc::*;
use similar_asserts::assert_eq;

#[test]
fn emission_logger_matches_asmjit_text() {
    let mut asm = CodeBuffer::new();
    asm.enable_logger();
    let label = asm.new_label();
    asm.comment("test comment");
    asm.bind(label).unwrap();
    asm.emit(|emitter| emitter.mov_rr(RAX, RBX)).unwrap();
    asm.emit(|emitter| emitter.mov_rm(RCX, qword_ptr(RBX, 16)))
        .unwrap();
    asm.emit(|emitter| emitter.test_ri(DIL, 2)).unwrap();
    asm.jcc_short(4, label).unwrap();
    asm.embed(&[0x66, 0x90]).unwrap();
    asm.align(8).unwrap();

    assert_eq!(
        asm.logger_text(),
        Some(
            r#"# test comment
L0:
    mov rax, rbx
    mov rcx, qword ptr [rbx+16]
    rex test dil, 2
    short jz L0
.db 0x66, 0x90
    align 8
"#
        )
    );
}
