use super::binding::{binary_index, binary_shift, matches_name};
use super::pico_mapper::pico;
use super::*;

mod tests {
    use super::*;

    fn avatar(params: &[(&str, ParamType)]) -> Vec<AvatarParam> {
        params
            .iter()
            .map(|(a, t)| AvatarParam {
                address: format!("/avatar/parameters/{a}"),
                ty: *t,
            })
            .collect()
    }

    fn sent(b: &Binding, d: &UnifiedData, addr: &str) -> Option<OscOut> {
        b.evaluate(d)
            .into_iter()
            .find(|(a, _)| a == &format!("/avatar/parameters/{addr}") || a == addr)
            .map(|(_, v)| v)
    }

    #[test]
    fn names_match_any_prefix_but_legacy_names_skip_versioned_parameters() {
        assert!(matches_name(
            "/avatar/parameters/FT/v2/JawOpen",
            "v2/JawOpen"
        ));
        assert!(matches_name("/avatar/parameters/v2/JawOpen", "v2/JawOpen"));
        assert!(matches_name("/avatar/parameters/JawOpen", "JawOpen"));
        assert!(!matches_name("/avatar/parameters/FT/v2/JawOpen", "JawOpen"));
        assert!(!matches_name(
            "/avatar/parameters/v2/MyJawOpen",
            "v2/JawOpen"
        ));
        assert_eq!(
            binary_index("/avatar/parameters/FT/v2/JawOpen4", "v2/JawOpen"),
            Some(4)
        );
        assert_eq!(
            binary_index("/avatar/parameters/FT/v2/JawOpen", "v2/JawOpen"),
            None
        );
        assert_eq!(
            binary_index("/avatar/parameters/TongueLongStep12", "TongueLongStep1"),
            Some(2)
        );
        assert_eq!(binary_shift(1), Some(0));
        assert_eq!(binary_shift(8), Some(3));
        assert_eq!(binary_shift(3), None);
    }

    #[test]
    fn binary_parameters_encode_like_vrcft() {
        let a = avatar(&[
            ("FT/v2/JawX1", ParamType::Bool),
            ("FT/v2/JawX2", ParamType::Bool),
            ("FT/v2/JawX4", ParamType::Bool),
            ("FT/v2/JawXNegative", ParamType::Bool),
        ]);
        let b = Binding::compile(&a, false, 1);
        let mut d = UnifiedData::default();
        d.shapes[Ue::JawLeft as usize] = 0.5; // JawX = -0.5 → 0.5 * 8 = 4 → bit 4, negative
        assert_eq!(sent(&b, &d, "FT/v2/JawXNegative"), Some(OscOut::Bool(true)));
        assert_eq!(sent(&b, &d, "FT/v2/JawX4"), Some(OscOut::Bool(true)));
        assert_eq!(sent(&b, &d, "FT/v2/JawX2"), Some(OscOut::Bool(false)));
        assert_eq!(sent(&b, &d, "FT/v2/JawX1"), Some(OscOut::Bool(false)));
        assert!(binary_bit(1.0, false, 8, 0));
        assert!(!binary_bit(-0.5, false, 8, 2));
    }

    #[test]
    fn pucker_hands_over_to_funnel_continuously() {
        let funnel_at = |pucker: f32, press: f32| {
            let mut face = FaceTrackingSnapshot {
                active: true,
                weights: vec![0.0; 52],
                ..FaceTrackingSnapshot::default()
            };
            face.weights[pico::MOUTH_PUCKER] = pucker;
            face.weights[pico::MOUTH_PRESS_L] = press;
            face.weights[pico::MOUTH_PRESS_R] = press;
            let d = PicoMapper::default().update(&face, &EyeTrackingSnapshot::default());
            (d.s(Ue::LipFunnelUpperLeft), d.s(Ue::LipPuckerUpperLeft))
        };
        // A full pucker with relaxed lips is an "o": all funnel, no double-driven pucker.
        let (funnel, pucker) = funnel_at(0.9, 0.0);
        assert!((funnel - 0.8).abs() < 1e-6 && pucker.abs() < 1e-6);
        // Pressed lips keep it a pucker.
        let (funnel, pucker) = funnel_at(0.9, 0.5);
        assert!(funnel.abs() < 1e-6 && (pucker - 0.8).abs() < 1e-6);
        // No jump across the old 0.3 switch.
        let (below, _) = funnel_at(0.399, 0.0);
        let (above, _) = funnel_at(0.401, 0.0);
        assert!((above - below).abs() < 0.01);
    }

    #[test]
    fn pico_tongue_reaches_v2_and_legacy_tongue_parameters() {
        let mut face = FaceTrackingSnapshot {
            active: true,
            weights: vec![0.0; 52],
            ..FaceTrackingSnapshot::default()
        };
        face.weights[pico::TONGUE_OUT] = 0.8;
        face.weights[pico::JAW_OPEN] = 1.0;
        let d = PicoMapper::default().update(&face, &EyeTrackingSnapshot::default());
        assert!((d.s(Ue::TongueOut) - 0.6).abs() < 1e-6);

        let a = avatar(&[
            ("FT/v2/TongueOut", ParamType::Float),
            ("TongueSteps", ParamType::Float),
            ("TongueLongStep1", ParamType::Float),
            ("TongueLongStep2", ParamType::Float),
        ]);
        let b = Binding::compile(&a, false, 1);
        let f = |addr| match sent(&b, &d, addr) {
            Some(OscOut::Float(v)) => v,
            other => panic!("{addr}: {other:?}"),
        };
        assert!((f("FT/v2/TongueOut") - 0.6).abs() < 1e-6);
        assert!((f("TongueLongStep1") - 1.0).abs() < 1e-6);
        assert!((f("TongueLongStep2") - 0.2).abs() < 1e-5);
        // -1 fully in, 0 on the edge, 1 fully out.
        assert!((f("TongueSteps") - 0.2).abs() < 1e-5);
    }

    #[test]
    fn native_eye_only_without_avatar_eye_parameters() {
        let none = Binding::compile(&avatar(&[("FT/v2/JawOpen", ParamType::Float)]), false, 1);
        assert!(none.native_gaze && none.native_lid);
        let gaze = Binding::compile(&avatar(&[("FT/v2/EyeLeftX", ParamType::Float)]), false, 1);
        assert!(!gaze.native_gaze && gaze.native_lid);
        let lid = Binding::compile(&avatar(&[("LeftEyeLid", ParamType::Float)]), false, 1);
        assert!(lid.native_gaze && !lid.native_lid);
        // Eyelids driven only through binary bits (no `Negative`) still count.
        let bits = Binding::compile(
            &avatar(&[
                ("FT/v2/EyeLidLeft1", ParamType::Bool),
                ("FT/v2/EyeLidLeft2", ParamType::Bool),
            ]),
            false,
            1,
        );
        assert!(!bits.native_lid);
    }

    #[test]
    fn native_face_tracking_avatars_get_only_the_blob() {
        let b = Binding::compile(&avatar(&[("FT/v2/JawOpen", ParamType::Float)]), true, 1);
        let mut d = UnifiedData::default();
        d.shapes[Ue::JawOpen as usize] = 1.0;
        let out = b.evaluate(&d);
        assert_eq!(out.len(), 1);
        let (addr, OscOut::Blob(blob)) = &out[0] else {
            panic!("{out:?}")
        };
        assert_eq!(addr, "/tracking/face/v1");
        assert_eq!(blob.len(), NATIVE_FACE_BLOB_LEN);
        assert_eq!(blob[14 + Ue::JawOpen as usize], 255);
    }

    #[test]
    fn audio_lipsync_alone_does_not_emit_eye_tracking() {
        let mut face = FaceTrackingSnapshot {
            active: true,
            weights: vec![0.0; 52],
            ..Default::default()
        };
        face.weights[pico::JAW_OPEN] = 0.6; // JawOpen only, no gaze or blink.
        let mut mapper = PicoMapper::default();
        let data = mapper.update(&face, &EyeTrackingSnapshot::default());
        assert!(data.expression_active);
        assert!(!data.eye_active);
        assert!(native_eye(&data, true, true).is_empty());
        face.weights[0] = 0.6; // Now a real eye blendshape is present.
        let data = mapper.update(&face, &EyeTrackingSnapshot::default());
        assert!(data.eye_active);
        assert_eq!(native_eye(&data, true, true).len(), 2);
    }

    #[test]
    fn eye_tracker_gaze_is_tangent_space() {
        let yaw = 20f32.to_radians();
        let dir = [yaw.sin(), 0.0, -yaw.cos()];
        let eye = EyeTrackingSnapshot {
            active: true,
            left_gaze_dir: dir,
            right_gaze_dir: dir,
            left_openness: 1.0,
            right_openness: 1.0,
            ..EyeTrackingSnapshot::default()
        };
        let d = PicoMapper::default().update(&FaceTrackingSnapshot::default(), &eye);
        assert!((d.left.yaw_deg() - 20.0).abs() < 1e-3);
        assert!(d.left.pitch_deg().abs() < 1e-3);
        assert!(d.eye_active);
    }

    #[test]
    fn synced_eyes_share_the_mean_gaze_and_params_use_the_range() {
        let dir = |deg: f32| {
            let r = deg.to_radians();
            [r.sin(), 0.0, -r.cos()]
        };
        let eye = EyeTrackingSnapshot {
            active: true,
            left_gaze_dir: dir(10.0),
            right_gaze_dir: dir(20.0),
            ..EyeTrackingSnapshot::default()
        };
        let face = FaceTrackingSnapshot::default();
        let mut m = PicoMapper::default();
        let d = m.update(&face, &eye);
        assert_eq!(d.left.gaze, d.right.gaze);
        assert!((d.left.yaw_deg() - 15.0).abs() < 0.2);
        // 15° of the default 30° range.
        assert!((d.param_gaze[0][0] - 0.5).abs() < 0.01);

        m.set_eye_options(EyeOptions {
            param_range_deg: None,
            sync_eyes: false,
        });
        let d = m.update(&face, &eye);
        assert!((d.left.yaw_deg() - 10.0).abs() < 1e-3);
        assert!((d.right.yaw_deg() - 20.0).abs() < 1e-3);
        assert_eq!(d.param_gaze[0], d.left.gaze);
    }

    #[test]
    fn every_unified_expression_has_a_v2_parameter() {
        let defs = param_defs();
        for name in UE_NAMES {
            let want = format!("v2/{name}");
            assert!(defs.iter().any(|d| d.name() == want), "{want}");
        }
        assert!(defs.iter().any(|d| d.name() == "TongueSteps"));
        assert!(defs.iter().any(|d| d.name() == "EyesDilation"));
    }

    #[test]
    fn evaluate_each_matches_evaluate() {
        let params = avatar(&[
            ("FT/v2/JawOpen", ParamType::Float),
            ("FT/v2/EyeLidLeft", ParamType::Float),
            ("FT/v2/MouthSmileLeft1", ParamType::Bool),
            ("FT/v2/MouthSmileLeft2", ParamType::Bool),
            ("EyeTrackingActive", ParamType::Bool),
        ]);
        let b = Binding::compile(&params, false, 1);
        let eye = EyeTrackingSnapshot {
            active: true,
            left_openness: 0.7,
            right_openness: 0.8,
            ..EyeTrackingSnapshot::default()
        };
        let mut face = FaceTrackingSnapshot::default();
        face.active = true;
        face.weights[7] = 0.42;
        face.weights[19] = 0.65;
        let mut m = PicoMapper::default();
        let d = m.update(&face, &eye);
        let expected = b.evaluate(&d);
        let mut actual = Vec::new();
        b.evaluate_each(&d, |addr, val| actual.push((addr.to_owned(), val)));
        assert_eq!(actual, expected);

        // Verify dense indexed slots are strictly increasing and within slot_count().
        let mut slots = Vec::new();
        b.evaluate_each_indexed(&d, |slot, _, _| slots.push(slot));
        assert!(slots.windows(2).all(|w| w[0] < w[1]));
        assert!(slots.iter().all(|&s| s < b.slot_count()));
    }
}
