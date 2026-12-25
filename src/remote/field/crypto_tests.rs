use super::*;
use crate::remote::proto::{TunnelFrame, tunnel_frame};
use sha2::{Digest, Sha256};

// 按跨端约定独立构造逐字节参考输入，验证方向、LF、原始随机数、序号及附加标签。
#[test]
fn tunnel_frames_match_shared_vectors() {
    let verifier = format!("{:x}", Sha256::digest(b"test-token"));
    let d = [0x11; 32];
    let p = [0x22; 32];
    let frame = TunnelFrame {
        payload: Some(tunnel_frame::Payload::Data(vec![0, 1, 2])),
    };
    assert_eq!(frame.encode_to_vec(), [0x22, 3, 0, 1, 2]);
    for (direction, prefix) in [
        (
            "dsp",
            b"mskdsp.field-relay.v1\ndevice-a\ndsp\ntest-tunnel\n".as_slice(),
        ),
        (
            "platform",
            b"mskdsp.field-relay.v1\ndevice-a\nplatform\ntest-tunnel\n".as_slice(),
        ),
    ] {
        let input = [prefix, &d, &p].concat();
        let mac = hmac::Key::new(hmac::HMAC_SHA256, verifier.as_bytes());
        let digest = hmac::sign(&mac, &input);
        let raw = aead::UnboundKey::new(&aead::AES_256_GCM, digest.as_ref()).unwrap();
        let reference = aead::LessSafeKey::new(raw);
        let create =
            || FrameCipher::new(&verifier, "device-a", direction, "test-tunnel", &d, &p).unwrap();
        let mut writer = create();
        let mut reader = create();
        for last in [0, 1] {
            let mut iv = [0; 12];
            iv[11] = last;
            let mut expected = frame.encode_to_vec();
            reference
                .seal_in_place_append_tag(
                    aead::Nonce::assume_unique_for_key(iv),
                    aead::Aad::empty(),
                    &mut expected,
                )
                .unwrap();
            let packet = writer.seal(frame.clone()).unwrap();
            assert_eq!(packet.sealed, expected);
            assert_eq!(reader.open::<TunnelFrame>(packet).unwrap(), frame);
        }
        writer.sequence = 1_u64 << 32;
        assert!(writer.seal(frame.clone()).is_err());
    }
}
