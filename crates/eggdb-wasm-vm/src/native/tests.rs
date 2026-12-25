use super::lower::{Condition, Target, translate};
use super::{aarch64, x86_64};
use crate::decode::Module;

const I32: u8 = 0x7f;

fn section(id: u8, items: &[Vec<u8>], out: &mut Vec<u8>) {
    let body: Vec<u8> = std::iter::once(items.len() as u8)
        .chain(items.concat())
        .collect();
    out.extend_from_slice(&[id, body.len() as u8]);
    out.extend_from_slice(&body);
}

fn module_of(locals: &[u8], code: &[u8]) -> Module {
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    section(1, &[vec![0x60, 1, I32, 1, I32]], &mut out);
    section(3, &[vec![0]], &mut out);
    section(5, &[vec![0, 1]], &mut out);
    let body = [locals, code].concat();
    section(10, &[[&[body.len() as u8][..], &body].concat()], &mut out);
    Module::parse(&out).unwrap()
}

fn is_translated(code: &[u8]) -> bool {
    let module = module_of(&[0], code);
    let both = [
        translate::<aarch64::Assembler>(&module).is_some(),
        translate::<x86_64::Assembler>(&module).is_some(),
    ];
    assert_eq!(both[0], both[1], "{code:x?}");
    both[0]
}

#[test]
fn only_code_that_passes_validation_is_translated() {
    assert!(is_translated(&[0x20, 0, 0x41, 1, 0x6a, 0x0b]));
    assert!(is_translated(&[
        0x20, 0, 0x04, 0x7f, 0x41, 1, 0x05, 0x41, 2, 0x0b, 0x0b
    ]));
    assert!(is_translated(&[0x00, 0x6a, 0x0b]));
    assert!(is_translated(&[0x02, 0x7f, 0x41, 7, 0x0c, 0, 0x0b, 0x0b]));
    for (refused, why) in [
        (&[0x0b][..], "no result"),
        (&[0x20, 0, 0x20, 0, 0x0b], "a value too many"),
        (&[0x42, 1, 0x28, 2, 0, 0x0b], "an address of 64 bits"),
        (
            &[0x20, 0, 0x02, 0x40, 0x1a, 0x0b, 0x41, 0, 0x0b],
            "a block that takes what is not its own",
        ),
        (&[0x20, 9, 0x0b], "a local that is not there"),
        (
            &[0x41, 0, 0x04, 0x7f, 0x41, 1, 0x0b, 0x0b],
            "an if with a result and no else",
        ),
        (&[0x41, 0, 0x0c, 3, 0x0b], "a branch out of the function"),
        (&[0x41, 0, 0x10, 9, 0x0b], "a call of nothing"),
        (&[0x41, 0, 0x11, 0, 0, 0x0b], "a table that is not there"),
    ] {
        assert!(!is_translated(refused), "{why}");
    }
}

#[test]
fn arm_instructions_are_encoded_as_the_manual_says() {
    let mut target = aarch64::Assembler::new();
    let (exit, check) = (super::lower::Label(0), super::lower::Label(1));
    target.bind(exit);
    target.bind(check);
    target.load_slot(9, 2);
    target.store_slot(3, 10);
    target.arithmetic(super::lower::Arithmetic::Add, false, 9, 10);
    target.compare_constant(true, 9, 5);
    target.set(11, Condition::Below);
    target.constant(12, 0x1_0002);
    target.count_zeros(false, true, 9);
    let words: Vec<u32> = target
        .finish()
        .unwrap()
        .chunks_exact(4)
        .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
        .collect();
    assert_eq!(
        words,
        [
            0xf940_0a89,
            0xf900_0e8a,
            0x0b0a_0129,
            0xf100_153f,
            0x1a9f_27eb,
            0xd280_004c,
            0xf2a0_002c,
            0xdac0_0129,
            0xdac0_1129,
        ]
    );
}

#[test]
fn intel_instructions_are_encoded_as_the_manual_says() {
    let mut target = x86_64::Assembler::new();
    target.bind(super::lower::Label(0));
    target.bind(super::lower::Label(1));
    target.load_slot(8, 2);
    target.store_slot(3, 6);
    target.arithmetic(super::lower::Arithmetic::Add, false, 8, 6);
    target.arithmetic(super::lower::Arithmetic::Multiply, true, 6, 9);
    target.store(1, 7, 6);
    target.select(10, 6, 7, 8);
    assert_eq!(
        target.finish().unwrap(),
        [
            &[0x4d, 0x8b, 0x84, 0x24, 0x10, 0, 0, 0][..],
            &[0x49, 0x89, 0xb4, 0x24, 0x18, 0, 0, 0],
            &[0x41, 0x01, 0xf0],
            &[0x49, 0x0f, 0xaf, 0xf1],
            &[0x41, 0x88, 0xb4, 0x3d, 0, 0, 0, 0],
            &[0x4d, 0x89, 0xc2, 0x85, 0xf6, 0x4c, 0x0f, 0x45, 0xd7],
        ]
        .concat()
    );
}
