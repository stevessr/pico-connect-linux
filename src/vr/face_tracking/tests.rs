use super::*;

#[test]
fn pupil_millimetres_map_onto_the_range_seen() {
    let mut r = PupilRange::default();
    // One sample: no range yet.
    r.observe(3.5);
    assert_eq!(r.normalize(3.5), Some(0.5));
    r.observe(4.5);
    assert!((r.normalize(4.0).unwrap() - 0.5).abs() < 1e-6);
    assert_eq!(r.normalize(4.5), Some(1.0));
    assert_eq!(r.normalize(3.5), Some(0.0));
    // Closed / lost eyes report 0 mm: ignored, the caller keeps the last value.
    r.observe(0.0);
    assert_eq!(r.normalize(0.0), None);
    assert!((r.normalize(4.0).unwrap() - 0.5).abs() < 1e-6);
}

#[test]
fn osc_f32_alignment_and_big_endian() {
    let m = encode_osc_message_f32("/avatar/parameters/FT/v2/JawOpen", 0.75);
    assert_eq!(m.len() % 4, 0);
    assert!(m.starts_with(b"/avatar/parameters/FT/v2/JawOpen\0"));
    let f = f32::from_be_bytes(m[m.len() - 4..].try_into().unwrap());
    assert!((f - 0.75).abs() < 1e-6);

    let bt = encode_osc_message_bool("/avatar/parameters/EyeTrackingActive", true);
    assert_eq!(bt.len() % 4, 0);
    assert!(bt.ends_with(b",T\0\0"));
    let bf = encode_osc_message_bool("/avatar/parameters/LipTrackingActive", false);
    assert_eq!(bf.len() % 4, 0);
    assert!(bf.ends_with(b",F\0\0"));
}

#[test]
fn vrcft_udp_bytes_match_vec_packet() {
    let mut face = FaceTrackingSnapshot::default();
    face.active = true;
    face.weights[0] = 0.25;
    face.weights[51] = 0.75;
    face.lip_weights = vec![0.5; 20];
    let arr = encode_pico_vrcft_udp_bytes(&face);
    let vec = encode_pico_vrcft_udp_packet(&face);
    assert_eq!(&arr[..], &vec[..]);
    assert_eq!(arr.len(), 72 * 4);
}

#[test]
fn face_snapshot_copy_from_reuses_weight_buffers() {
    let mut dst = FaceTrackingSnapshot::default();
    dst.weights.reserve(72);
    dst.lip_weights.reserve(20);
    let weights_ptr = dst.weights.as_ptr();
    let lip_ptr = dst.lip_weights.as_ptr();

    let src = FaceTrackingSnapshot {
        active: true,
        upper_valid: true,
        lower_valid: true,
        timestamp_ns: 123_456,
        weights: (0..72).map(|i| i as f32 / 72.0).collect(),
        lip_weights: (0..20).map(|i| i as f32 / 20.0).collect(),
    };
    dst.copy_from(&src);
    assert!(dst.active && dst.upper_valid && dst.lower_valid);
    assert_eq!(dst.timestamp_ns, 123_456);
    assert_eq!(dst.weights, src.weights);
    assert_eq!(dst.lip_weights, src.lip_weights);
    assert_eq!(dst.weights.as_ptr(), weights_ptr);
    assert_eq!(dst.lip_weights.as_ptr(), lip_ptr);
}

#[tokio::test]
async fn osc_forwarder_deduplicates_dense_slots_and_resets_on_binding_generation() {
    use std::sync::{Arc, RwLock};
    use crate::vr::vrcft::{AvatarParam, Binding, ParamType};

    let rx = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = rx.local_addr().unwrap();
    let discovery = Arc::new(RwLock::new(OscQueryDiscoveryState {
        vrchat_osc_target: Some(target),
        avatar_params: Some(Arc::new(Binding::compile(
            &[AvatarParam {
                address: "/avatar/parameters/FT/v2/JawOpen".into(),
                ty: ParamType::Float,
            }],
            false,
            1,
        ))),
        ..Default::default()
    }));
    let mut fwd = OscFaceForwarder::new(target, true, Arc::clone(&discovery));
    let mut face = FaceTrackingSnapshot::default();
    face.active = true;
    face.weights[7] = 0.5;
    let eye = EyeTrackingSnapshot::default();

    // First send emits bundle.
    fwd.send_face_and_eye(&face, &eye).await;
    let mut buf = [0u8; 2048];
    let n = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert!(n > 16);

    // Identical second send within 2 s refresh window sends nothing (dense slot cache hit).
    fwd.send_face_and_eye(&face, &eye).await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(40), rx.recv(&mut buf))
            .await
            .is_err()
    );

    // Generation bump to full-face native blob avatar resets slot cache and emits blob inline.
    discovery.write().unwrap().avatar_params = Some(Arc::new(Binding::compile(&[], true, 2)));
    fwd.send_face_and_eye(&face, &eye).await;
    let n2 = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert!(n2 > 16);
    assert!(buf[..n2].windows(17).any(|w| w == b"/tracking/face/v1"));
}
