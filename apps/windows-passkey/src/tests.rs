use super::*;
use crate::cbor::{Value as V, decode, encode};
use sha2::{Digest, Sha256};

fn map(fields: Vec<(&str, V)>) -> V {
    V::Map(
        fields
            .into_iter()
            .map(|(k, v)| (V::Text(k.into()), v))
            .collect(),
    )
}
fn numbers(fields: Vec<(i128, V)>) -> V {
    V::Map(
        fields
            .into_iter()
            .map(|(k, v)| (V::Integer(k), v))
            .collect(),
    )
}
fn set(map: &mut V, key: &str, value: V) {
    let V::Map(fields) = map else { panic!("map") };
    let key = V::Text(key.into());
    if let Some((_, old)) = fields.iter_mut().find(|(k, _)| k == &key) {
        *old = value
    } else {
        fields.push((key, value))
    }
}
fn data(create: bool) -> Vec<u8> {
    format!(r#"{{ "type":"webauthn.{}", "challenge":"YWJj", "origin":"http://localhost:8443", "crossOrigin":false, "opaque-extension":{{"future":17}} }}"#,if create{"create"}else{"get"}).into_bytes()
}
fn packet(bytes: &[u8], create: bool) -> V {
    let hash = V::Bytes(Sha256::digest(bytes).to_vec());
    let ctap = if create {
        numbers(vec![
            (1, hash),
            (
                2,
                map(vec![
                    ("id", V::Text("localhost".into())),
                    ("name", V::Text("Local fixture".into())),
                ]),
            ),
            (
                3,
                map(vec![
                    ("id", V::Bytes(vec![1])),
                    ("name", V::Text("fixture".into())),
                    ("displayName", V::Text("Fixture".into())),
                ]),
            ),
            (
                4,
                V::Array(vec![map(vec![
                    ("type", V::Text("public-key".into())),
                    ("alg", V::Integer(-7)),
                ])]),
            ),
        ])
    } else {
        numbers(vec![(1, V::Text("localhost".into())), (2, hash)])
    };
    let mut raw = vec![if create { 1 } else { 2 }];
    raw.extend(encode(&ctap));
    map(vec![
        ("command", V::Integer(5)),
        ("request", V::Bytes(raw)),
        ("clientDataJSON", V::Bytes(bytes.into())),
        (
            "webAuthNPara",
            map(vec![
                ("userVerification", V::Integer(1)),
                ("cancellationId", V::Bytes(vec![7; 16])),
                ("wnd", V::Integer(0x1_0000_1234)),
            ]),
        ),
    ])
}
fn parsed(v: &V) -> Prepared {
    match Request::parse(&encode(v)).unwrap() {
        Request::Authenticate(p) => *p,
        _ => panic!("auth"),
    }
}
fn rejected(v: &V, expected: Reject) {
    assert!(matches!(Request::parse(&encode(v)),Err(e) if e==expected));
}
fn policy() -> Policy {
    Policy::new(vec![OriginRule {
        origin: "http://localhost:8443".into(),
        rp_id: "localhost".into(),
        allow_http_localhost: true,
    }])
    .unwrap()
}
fn ctap_change(packet: &mut V, change: impl FnOnce(&mut V)) {
    let original = packet.required("request").unwrap().bytes().unwrap();
    let mut raw = vec![original[0]];
    let mut value = decode(&original[1..]).unwrap();
    change(&mut value);
    raw.extend(encode(&value));
    set(packet, "request", V::Bytes(raw));
}

#[test]
fn exact_client_data_hash_and_consent_survive_without_an_authenticator() {
    for create in [false, true] {
        let bytes = data(create);
        let packet = packet(&bytes, create);
        let wire = encode(&packet);
        let prepared = parsed(&packet);
        assert_eq!(prepared.client_data_json(), bytes);
        assert_eq!(
            prepared.summary().client_data_sha256,
            <[u8; 32]>::from(Sha256::digest(&bytes))
        );
        assert_eq!(
            prepared.summary().request_sha256,
            <[u8; 32]>::from(Sha256::digest(&wire))
        );
        assert_eq!(prepared.cancellation_id(), Some([7; 16]));
        assert_eq!(prepared.caller_window(), Some(0x1_0000_1234));
        let digest = prepared.summary().request_sha256;
        let authorized = prepared
            .authorize(
                &policy(),
                Consent::AllowOnce {
                    request_sha256: digest,
                },
            )
            .unwrap();
        #[cfg(not(windows))]
        let _ = authorized;
        #[cfg(windows)]
        match authorized.into_native() {
            NativeRequest::Create(native) => {
                assert_eq!(native.client_data_json, bytes);
                assert_eq!(native.algorithms, vec![-7]);
            }
            NativeRequest::Get(native) => assert_eq!(native.client_data_json, bytes),
        }
    }
}

#[test]
fn no_remote_origin_or_digest_can_create_local_consent() {
    let request = packet(&data(false), false);
    assert!(policy().permits(&parsed(&request)));
    assert!(!Policy::new(Vec::new()).unwrap().permits(&parsed(&request)));
    let foreign_port = String::from_utf8(data(false))
        .unwrap()
        .replace(":8443", ":8444");
    let foreign_request = parsed(&packet(foreign_port.as_bytes(), false));
    assert!(!policy().permits(&foreign_request));
    let foreign_hash = foreign_request.summary().request_sha256;
    assert!(matches!(
        foreign_request.authorize(
            &policy(),
            Consent::AllowOnce {
                request_sha256: foreign_hash
            }
        ),
        Err(Reject::Denied)
    ));
    assert!(matches!(
        parsed(&request).authorize(&policy(), Consent::Reject),
        Err(Reject::Cancelled)
    ));
    assert!(matches!(
        parsed(&request).authorize(
            &policy(),
            Consent::AllowOnce {
                request_sha256: [0; 32]
            }
        ),
        Err(Reject::Denied)
    ));
    let p = parsed(&request);
    let digest = p.summary().request_sha256;
    assert!(matches!(
        p.authorize(
            &Policy::new(Vec::new()).unwrap(),
            Consent::AllowOnce {
                request_sha256: digest
            }
        ),
        Err(Reject::Denied)
    ));
    let mut changed = request.clone();
    set(&mut changed, "timeout", V::Integer(20));
    assert!(matches!(
        parsed(&changed).authorize(
            &policy(),
            Consent::AllowOnce {
                request_sha256: digest
            }
        ),
        Err(Reject::Denied)
    ));
}

#[test]
fn local_origin_rules_reject_suffixes_public_suffixes_embedding_and_normalization() {
    for (origin, rp) in [
        ("https://com", "com"),
        ("https://co.uk", "co.uk"),
        ("https://github.io", "github.io"),
        ("https://a.example.com", "example.com"),
        ("https://example.com/", "example.com"),
        ("https://example.com:443", "example.com"),
        ("https://user@example.com", "example.com"),
        ("https://127.0.0.1", "127.0.0.1"),
        ("https://example.com.", "example.com."),
        ("https://example..com", "example..com"),
        ("https://-example.com", "-example.com"),
        ("https://example_.com", "example_.com"),
        ("http://localhost:8443", "localhost"),
    ] {
        assert!(
            Policy::new(vec![OriginRule {
                origin: origin.into(),
                rp_id: rp.into(),
                allow_http_localhost: false
            }])
            .is_err(),
            "{origin} {rp}"
        );
    }
    assert!(
        Policy::new(vec![OriginRule {
            origin: "https://login.example.com".into(),
            rp_id: "login.example.com".into(),
            allow_http_localhost: false
        }])
        .is_ok()
    );
    for extra in [
        r#", "crossOrigin":true"#,
        r#", "topOrigin":"https://parent.example""#,
    ] {
        let data = format!(
            r#"{{"type":"webauthn.get","origin":"http://localhost:8443","challenge":"YWJj"{extra}}}"#
        );
        rejected(&packet(data.as_bytes(), false), Reject::Unsupported);
    }
}

#[test]
fn client_data_tampering_duplicate_security_fields_and_invalid_challenge_reject() {
    let mut value = packet(&data(false), false);
    set(&mut value, "clientDataJSON", V::Bytes(b"{}".to_vec()));
    rejected(&value, Reject::Invalid);
    for data in [
        r#"{"type":"webauthn.get","origin":"http://localhost:8443","origin":"https://evil.example","challenge":"YWJj"}"#,
        r#"{"type":"webauthn.get","origin":"http://localhost:8443","challenge":"YQ=="}"#,
        r#"{"type":"webauthn.create","origin":"http://localhost:8443","challenge":"YWJj"}"#,
    ] {
        rejected(&packet(data.as_bytes(), false), Reject::Invalid);
    }
}

#[test]
fn unsupported_fields_options_flags_and_extensions_are_not_silently_dropped() {
    for key in ["version", "future", "rpId", "hmacSecretSaltValues"] {
        let mut value = packet(&data(false), false);
        set(&mut value, key, V::Integer(1));
        rejected(&value, Reject::Unsupported);
    }
    for flags in [0x20000, 0x40000, 0x100000, 0x800000, 0x4000000, 0x10000000] {
        let mut value = packet(&data(false), false);
        set(&mut value, "flags", V::Integer(flags));
        rejected(&value, Reject::Unsupported);
    }
    for extension in ["prf", "hmac-secret", "credProtect", "largeBlob", "unknown"] {
        let mut value = packet(&data(false), false);
        ctap_change(&mut value, |ctap| {
            let V::Map(m) = ctap else { unreachable!() };
            m.push((V::Integer(4), map(vec![(extension, V::Bool(false))])));
        });
        rejected(&value, Reject::Unsupported);
    }
    for (key, value) in [
        ("enterpriseAttestation", V::Integer(1)),
        ("largeBlobSupport", V::Integer(1)),
        ("transportHint", V::Text("usb".into())),
        ("userVerification", V::Integer(0)),
        ("attestationPreference", V::Integer(2)),
        ("attestationPreference", V::Integer(4)),
    ] {
        let mut outer = packet(&data(false), false);
        let mut options = outer.required("webAuthNPara").unwrap().clone();
        set(&mut options, key, value);
        set(&mut outer, "webAuthNPara", options);
        rejected(&outer, Reject::Unsupported);
    }
}

#[test]
fn valid_resident_preference_is_preserved_and_transport_constraints_reject() {
    let mut value = packet(&data(true), true);
    let mut options = value.required("webAuthNPara").unwrap().clone();
    set(&mut options, "requireResident", V::Bool(true));
    set(&mut options, "preferResident", V::Bool(true));
    set(&mut value, "webAuthNPara", options);
    let p = parsed(&value);
    let hash = p.summary().request_sha256;
    #[cfg(not(windows))]
    let _ = hash;
    #[cfg(windows)]
    match p
        .authorize(
            &policy(),
            Consent::AllowOnce {
                request_sha256: hash,
            },
        )
        .unwrap()
        .into_native()
    {
        NativeRequest::Create(p) => assert!(matches!(
            p.options.resident_key,
            anyremote_windows_webauthn::ResidentKey::Preferred
        )),
        _ => panic!("create"),
    }
    let mut value = packet(&data(false), false);
    ctap_change(&mut value, |ctap| {
        let V::Map(m) = ctap else { unreachable!() };
        m.push((
            V::Integer(3),
            V::Array(vec![map(vec![
                ("type", V::Text("public-key".into())),
                ("id", V::Bytes(vec![1])),
                ("transports", V::Integer(1)),
            ])]),
        ));
    });
    rejected(&value, Reject::Unsupported);
}

#[test]
fn capability_cancel_and_refusal_are_complete_legal_native_responses() {
    assert!(matches!(
        Request::parse(&encode(&map(vec![("command", V::Integer(8))]))).unwrap(),
        Request::ApiVersion
    ));
    assert!(matches!(
        Request::parse(&encode(&map(vec![("command", V::Integer(6))]))).unwrap(),
        Request::PlatformAvailable
    ));
    let cancel = map(vec![
        ("command", V::Integer(7)),
        ("request", V::Bytes(vec![7; 16])),
    ]);
    assert!(
        matches!(Request::parse(&encode(&cancel)).unwrap(),Request::Cancel{cancellation} if cancellation==[7;16])
    );
    assert_eq!(capability_response(3), vec![0, 0, 0, 0, 3, 0, 0, 0]);
    assert_eq!(
        failure_response(Reject::Cancelled),
        0x8009_0036u32.to_le_bytes()
    );
    for command in [0, 9, 12, 999] {
        rejected(
            &map(vec![("command", V::Integer(command))]),
            Reject::Unsupported,
        );
    }
    for length in [0, 15, 17] {
        rejected(
            &map(vec![
                ("command", V::Integer(7)),
                ("request", V::Bytes(vec![1; length])),
            ]),
            Reject::Invalid,
        );
    }
    rejected(
        &map(vec![
            ("command", V::Integer(8)),
            ("request", V::Bytes(vec![])),
        ]),
        Reject::Unsupported,
    );
}

#[test]
fn all_truncations_duplicates_trailing_and_oversize_reject_before_authentication() {
    let wire = encode(&packet(&data(false), false));
    for end in 0..wire.len() {
        assert!(Request::parse(&wire[..end]).is_err(), "{end}");
    }
    let mut trailing = wire.clone();
    trailing.push(0);
    assert!(Request::parse(&trailing).is_err());
    assert!(Request::parse(&vec![0; MAX_PACKET + 1]).is_err());
    for bytes in [
        vec![0x5b, 255, 255, 255, 255, 255, 255, 255, 255],
        vec![0x9b, 255, 255, 255, 255, 255, 255, 255, 255],
        vec![0xa2, 0x61, b'x', 0, 0x61, b'x', 1],
        vec![0xa2, 0, 0, 0x18, 0, 1],
    ] {
        assert!(decode(&bytes).is_err());
    }
    let mut deep = vec![0x81; 18];
    deep.push(0);
    assert!(decode(&deep).is_err());
    for bytes in [vec![0x9f, 0xff], vec![0xc0, 0], vec![0xf9, 0, 0]] {
        assert_eq!(decode(&bytes), Err(Reject::Unsupported));
    }
}

fn raw_packet_for(origin: &str, rp: &str) -> V {
    let client_data = format!(
        r#"{{"type":"webauthn.get","challenge":"YWJj","origin":"{origin}","crossOrigin":false}}"#
    )
    .into_bytes();
    let hash = V::Bytes(Sha256::digest(&client_data).to_vec());
    let ctap = numbers(vec![(1, V::Text(rp.into())), (2, hash)]);
    let mut raw = vec![2];
    raw.extend(encode(&ctap));
    map(vec![
        ("command", V::Integer(5)),
        ("request", V::Bytes(raw)),
        ("clientDataJSON", V::Bytes(client_data)),
        (
            "webAuthNPara",
            map(vec![("userVerification", V::Integer(1))]),
        ),
    ])
}

fn packet_for(origin: &str, rp: &str) -> Prepared {
    parsed(&raw_packet_for(origin, rp))
}

#[test]
fn interactive_https_policy_enforces_registrable_domains_and_localhost_opt_in() {
    let strict = Policy::interactive_https(false);
    let dev = Policy::interactive_https(true);

    assert!(strict.permits(&packet_for("https://github.com", "github.com")));
    assert!(strict.permits(&packet_for("https://accounts.google.com", "google.com")));
    assert!(strict.permits(&packet_for("https://localhost:8443", "localhost")));
    assert!(!strict.permits(&packet_for("http://localhost:8443", "localhost")));
    assert!(dev.permits(&packet_for("http://localhost:8443", "localhost")));

    for (bad_origin, bad_rp) in [
        ("https://evil.example.com", "other.com"),
        ("https://a.github.io", "github.io"),
        ("http://github.com", "github.com"),
    ] {
        assert!(
            Request::parse(&encode(&raw_packet_for(bad_origin, bad_rp))).is_err(),
            "{bad_origin} -> {bad_rp}"
        );
    }
}

#[cfg(windows)]
#[test]
fn credential_response_encodes_ms_rdpewa_create_and_assertion_envelopes() {
    use anyremote_windows_webauthn::{Assertion, CreatedCredential, Credential};

    let mut create_auth = vec![0u8; 55];
    create_auth[32] = 0x45;
    create_auth[37..53].copy_from_slice(&[0xAB; 16]);
    let attestation = encode(&map(vec![
        ("fmt", V::Text("none".into())),
        ("authData", V::Bytes(create_auth.clone())),
        ("attStmt", V::Map(vec![])),
    ]));
    let created = Credential::Created(CreatedCredential {
        id: vec![1, 2, 3, 4],
        client_data_json: data(true),
        attestation_object: attestation,
        authenticator_data: create_auth.clone(),
        resident_key: Some(true),
        used_transport: 16,
    });

    let wire = credential_response(&created).unwrap();
    assert_eq!(&wire[..4], &0u32.to_le_bytes());
    let outer = decode(&wire[4..]).unwrap();
    assert_eq!(outer.required("status").unwrap().uint().unwrap(), 0);
    let device = outer.required("deviceInfo").unwrap();
    assert_eq!(
        device.required("providerType").unwrap().text().unwrap(),
        "Platform"
    );
    assert_eq!(device.required("uvStatus").unwrap().uint().unwrap(), 1);
    assert_eq!(
        device.required("aaGuid").unwrap().bytes().unwrap(),
        [0xAB; 16]
    );
    assert!(device.required("residentKey").unwrap().boolean().unwrap());
    let ctap_create = outer.required("response").unwrap().bytes().unwrap();
    assert_eq!(ctap_create[0], 0);
    let inner_create = decode(&ctap_create[1..]).unwrap();
    assert_eq!(
        inner_create.required_number(1).unwrap().text().unwrap(),
        "none"
    );
    assert_eq!(
        inner_create.required_number(2).unwrap().bytes().unwrap(),
        create_auth.as_slice()
    );

    let mut get_auth = vec![0x51; 37];
    get_auth[32] = 0x05;
    let assertion = Credential::Assertion(Assertion {
        id: vec![7, 8, 9],
        client_data_json: data(false),
        authenticator_data: get_auth.clone(),
        signature: vec![11, 22, 33, 44],
        user_handle: Some(vec![99, 100]),
        used_transport: 1,
    });
    let wire_get = credential_response(&assertion).unwrap();
    assert_eq!(&wire_get[..4], &0u32.to_le_bytes());
    let outer_get = decode(&wire_get[4..]).unwrap();
    let device_get = outer_get.required("deviceInfo").unwrap();
    assert_eq!(
        device_get.required("providerType").unwrap().text().unwrap(),
        "Hid"
    );
    let ctap_get = outer_get.required("response").unwrap().bytes().unwrap();
    assert_eq!(ctap_get[0], 0);
    let inner_get = decode(&ctap_get[1..]).unwrap();
    assert_eq!(
        inner_get
            .required_number(1)
            .unwrap()
            .required("id")
            .unwrap()
            .bytes()
            .unwrap(),
        [7, 8, 9]
    );
    assert_eq!(
        inner_get.required_number(2).unwrap().bytes().unwrap(),
        get_auth.as_slice()
    );
    assert_eq!(
        inner_get.required_number(3).unwrap().bytes().unwrap(),
        [11, 22, 33, 44]
    );
    assert_eq!(
        inner_get
            .required_number(4)
            .unwrap()
            .required("id")
            .unwrap()
            .bytes()
            .unwrap(),
        [99, 100]
    );
    assert_eq!(cancel_response(), 0u32.to_le_bytes());
}

fn decode_hex(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0);
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn real_windows11_rdpewa_envelopes_and_cred_protect_parse_cleanly() {
    let win11_cmd8 = decode_hex(
        "A967636F6D6D616E640865666C616773006774696D656F7574006D7472616E73616374696F6E4964\
         50000000000000000000000000000000007566696C7465724879627269645472616E73706F7274F4\
         782061757468656E74696361746F72496E666F4C6F676F526571756573745479706500781F706C75\
         67696E4175746F66696C6C5363656E6172696F537570706F72746564F46F75765472616E73616374\
         696F6E4964500000000000000000000000000000000071746869726450617274795061796D656E74F4",
    );
    assert!(matches!(
        Request::parse(&win11_cmd8).unwrap(),
        Request::ApiVersion
    ));

    let win11_cmd6 = decode_hex(
        "A967636F6D6D616E640665666C616773006774696D656F7574006D7472616E73616374696F6E4964\
         50000000000000000000000000000000007566696C7465724879627269645472616E73706F7274F4\
         782061757468656E74696361746F72496E666F4C6F676F526571756573745479706500781F706C75\
         67696E4175746F66696C6C5363656E6172696F537570706F72746564F46F75765472616E73616374\
         696F6E4964500000000000000000000000000000000071746869726450617274795061796D656E74F4",
    );
    assert!(matches!(
        Request::parse(&win11_cmd6).unwrap(),
        Request::PlatformAvailable
    ));

    let win11_cmd7 = decode_hex(
        "AA67636F6D6D616E640765666C616773006774696D656F7574006D7472616E73616374696F6E4964\
         500000000000000000000000000000000067726571756573745070F3B6B41FE12240B018D8E9023D\
         295C7566696C7465724879627269645472616E73706F7274F4782061757468656E74696361746F72\
         496E666F4C6F676F526571756573745479706500781F706C7567696E4175746F66696C6C5363656E\
         6172696F537570706F72746564F46F75765472616E73616374696F6E496450000000000000000000\
         0000000000000071746869726450617274795061796D656E74F4",
    );
    assert!(matches!(
        Request::parse(&win11_cmd7).unwrap(),
        Request::Cancel { cancellation }
            if cancellation
                == [
                    0x70, 0xF3, 0xB6, 0xB4, 0x1F, 0xE1, 0x22, 0x40,
                    0xB0, 0x18, 0xD8, 0xE9, 0x02, 0x3D, 0x29, 0x5C,
                ]
    ));

    // Real Edge GetAssertion on Windows 11 sends attestationPreference=0, timeout=0/300000,
    // filterHybridTransport=true, and the 3 plugin metadata defaults.
    let mut win11_get = packet(&data(false), false);
    set(&mut win11_get, "timeout", V::Integer(0));
    set(&mut win11_get, "filterHybridTransport", V::Bool(true));
    set(
        &mut win11_get,
        "authenticatorInfoLogoRequestType",
        V::Integer(0),
    );
    set(
        &mut win11_get,
        "pluginAutofillScenarioSupported",
        V::Bool(false),
    );
    set(&mut win11_get, "uvTransactionId", V::Bytes(vec![0; 16]));
    let mut get_para = win11_get.required("webAuthNPara").unwrap().clone();
    set(&mut get_para, "attestationPreference", V::Integer(0));
    set(&mut win11_get, "webAuthNPara", get_para);
    let parsed_get = parsed(&win11_get);
    assert_eq!(parsed_get.summary().timeout_ms, 60_000);

    // Real Edge MakeCredential on Windows 11 attaches CTAP 6 {"credProtect": 2}.
    let mut win11_create = packet(&data(true), true);
    ctap_change(&mut win11_create, |ctap| {
        let V::Map(m) = ctap else { unreachable!() };
        m.push((V::Integer(6), map(vec![("credProtect", V::Integer(2))])));
    });
    let parsed_create = parsed(&win11_create);
    let digest = parsed_create.summary().request_sha256;
    #[cfg(not(windows))]
    let _ = digest;
    #[cfg(windows)]
    match parsed_create
        .authorize(
            &policy(),
            Consent::AllowOnce {
                request_sha256: digest,
            },
        )
        .unwrap()
        .into_native()
    {
        NativeRequest::Create(native) => assert_eq!(
            native.options.credential_protection,
            Some(anyremote_windows_webauthn::CredentialProtection::UserVerificationOptionalWithCredentialIdList)
        ),
        _ => panic!("expected create"),
    }
}
