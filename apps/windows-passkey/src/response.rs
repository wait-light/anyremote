use crate::Reject;
#[cfg(windows)]
use crate::{
    MAX_PACKET, Result,
    cbor::{Value, decode, encode},
};

/// RDPEWA HRESULT followed by a little-endian API version or BOOL.
pub fn capability_response(value: u32) -> Vec<u8> {
    [0u32.to_le_bytes(), value.to_le_bytes()].concat()
}

/// RDPEWA Command 7 (`CancelCurrentOperation`) completes with `S_OK` and no body.
pub fn cancel_response() -> Vec<u8> {
    0u32.to_le_bytes().to_vec()
}

/// Explicit user decline, unsupported requirements or invalid bytes complete the
/// native channel with a failing HRESULT and no invented authenticator output.
pub fn failure_response(reason: Reject) -> Vec<u8> {
    reason.hresult().to_le_bytes().to_vec()
}

#[cfg(windows)]
fn text_map(entries: Vec<(&str, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (Value::Text(k.into()), v))
            .collect(),
    )
}

#[cfg(windows)]
fn transport_provider(transports: u32) -> &'static str {
    if transports & 1 != 0 {
        "Hid"
    } else if transports & 2 != 0 {
        "Nfc"
    } else if transports & 4 != 0 {
        "Ble"
    } else {
        "Platform"
    }
}

/// Encode a completed Windows WebAuthn create or assertion result into the
/// MS-RDPEWA 4.4.1.2 / 4.4.2.2 wire envelope (`S_OK` + CBOR response map).
#[cfg(windows)]
pub fn credential_response(credential: &anyremote_windows_webauthn::Credential) -> Result<Vec<u8>> {
    let (auth, transports, create_meta, inner) = match credential {
        anyremote_windows_webauthn::Credential::Created(created) => {
            if created.id.is_empty() || created.authenticator_data.len() < 53 {
                return Err(Reject::Invalid);
            }
            let attestation = decode(&created.attestation_object)?;
            let fmt = attestation.required("fmt")?.clone();
            let auth_data = attestation.required("authData")?.clone();
            let att_stmt = attestation.required("attStmt")?.clone();
            let aaguid = created.authenticator_data[37..53].to_vec();
            let resident = created.resident_key.unwrap_or(false);
            let map = Value::Map(vec![
                (Value::Integer(1), fmt),
                (Value::Integer(2), auth_data),
                (Value::Integer(3), att_stmt),
            ]);
            (
                created.authenticator_data.as_slice(),
                created.used_transport,
                Some((aaguid, resident)),
                map,
            )
        }
        anyremote_windows_webauthn::Credential::Assertion(assertion) => {
            if assertion.id.is_empty()
                || assertion.authenticator_data.len() < 37
                || assertion.signature.is_empty()
            {
                return Err(Reject::Invalid);
            }
            let mut fields = vec![
                (
                    Value::Integer(1),
                    text_map(vec![
                        ("id", Value::Bytes(assertion.id.clone())),
                        ("type", Value::Text("public-key".into())),
                    ]),
                ),
                (
                    Value::Integer(2),
                    Value::Bytes(assertion.authenticator_data.clone()),
                ),
                (Value::Integer(3), Value::Bytes(assertion.signature.clone())),
            ];
            if let Some(user_handle) = &assertion.user_handle
                && !user_handle.is_empty()
            {
                fields.push((
                    Value::Integer(4),
                    text_map(vec![("id", Value::Bytes(user_handle.clone()))]),
                ));
            }
            (
                assertion.authenticator_data.as_slice(),
                assertion.used_transport,
                None,
                Value::Map(fields),
            )
        }
    };

    let mut ctap = vec![0u8];
    ctap.extend(encode(&inner));

    let mut device = vec![
        ("maxMsgSize", Value::Integer(MAX_PACKET as i128)),
        (
            "providerType",
            Value::Text(transport_provider(transports).into()),
        ),
        ("providerName", Value::Text("AnyRemote Host".into())),
        (
            "uvStatus",
            Value::Integer(if auth[32] & 4 != 0 { 1 } else { 3 }),
        ),
        ("transports", Value::Integer(i128::from(transports))),
    ];
    if let Some((aaguid, resident_key)) = create_meta {
        device.push(("aaGuid", Value::Bytes(aaguid)));
        device.push(("residentKey", Value::Bool(resident_key)));
    }

    let cbor = encode(&text_map(vec![
        ("deviceInfo", text_map(device)),
        ("status", Value::Integer(0)),
        ("response", Value::Bytes(ctap)),
    ]));
    let total = 4usize.saturating_add(cbor.len());
    if total > MAX_PACKET {
        return Err(Reject::Invalid);
    }

    let mut wire = Vec::with_capacity(total);
    wire.extend_from_slice(&0u32.to_le_bytes());
    wire.extend_from_slice(&cbor);
    Ok(wire)
}
