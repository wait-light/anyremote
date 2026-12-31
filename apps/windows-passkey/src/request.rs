use crate::{
    MAX_CLIENT_DATA, MAX_TIMEOUT_MS, Reject, Result,
    cbor::{self, Value},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationKind {
    Create,
    Get,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Summary {
    pub kind: OperationKind,
    pub origin: String,
    pub rp_id: String,
    pub request_sha256: [u8; 32],
    pub client_data_sha256: [u8; 32],
    pub timeout_ms: u32,
}

pub enum Request {
    ApiVersion,
    PlatformAvailable,
    /// Match this UUID against an inflight operation in the *same authenticated
    /// session grant*. Windows may use a separate WTS channel for cancellation.
    Cancel {
        cancellation: [u8; 16],
    },
    Authenticate(Box<Prepared>),
}
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Prepared {
    summary: Summary,
    cancellation: Option<[u8; 16]>,
    transaction: Option<[u8; 16]>,
    caller_window: Option<u64>,
    client_data: Vec<u8>,
    options: Options,
    operation: Operation,
}
#[cfg_attr(not(windows), allow(dead_code))]
struct Options {
    attachment: u32,
    verification: u32,
    attestation: u32,
    resident: u32,
}
#[cfg_attr(not(windows), allow(dead_code))]
enum Operation {
    Create {
        rp_name: String,
        user_id: Vec<u8>,
        user_name: String,
        display_name: String,
        algorithms: Vec<i32>,
        exclude: Vec<Vec<u8>>,
        cred_protect: Option<u32>,
    },
    Get {
        allow: Vec<Vec<u8>>,
    },
}
impl Prepared {
    pub fn summary(&self) -> &Summary {
        &self.summary
    }
    pub fn cancellation_id(&self) -> Option<[u8; 16]> {
        self.cancellation
    }
    pub fn transaction_id(&self) -> Option<[u8; 16]> {
        self.transaction
    }
    /// An untrusted remote source identity hint, never a local UI owner HWND.
    pub fn caller_window(&self) -> Option<u64> {
        self.caller_window
    }
    pub fn client_data_json(&self) -> &[u8] {
        &self.client_data
    }
}
fn guid(value: Option<&Value>) -> Result<Option<[u8; 16]>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.bytes()?.try_into().map(Some).map_err(|_| Reject::Invalid),
    }
}
fn uint(v: Option<&Value>, default: u32) -> Result<u32> {
    match v {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.uint(),
    }
}
fn flag(v: Option<&Value>) -> Result<bool> {
    match v {
        None | Some(Value::Null) => Ok(false),
        Some(v) => v.boolean(),
    }
}
fn validate_common_outer(outer: &Value, allow_hybrid_filter: bool) -> Result<Option<[u8; 16]>> {
    if flag(outer.field("thirdPartyPayment"))?
        || flag(outer.field("remoteWebAuthn"))?
        || flag(outer.field("pluginAutofillScenarioSupported"))?
        || flag(outer.field("autoFill"))?
        || (!allow_hybrid_filter && flag(outer.field("filterHybridTransport"))?)
    {
        return Err(Reject::Unsupported);
    }
    let _ = flag(outer.field("filterHybridTransport"))?;
    let _ = flag(outer.field("browserInPrivateMode"))?;
    if uint(outer.field("authenticatorInfoLogoRequestType"), 0)? != 0 {
        return Err(Reject::Unsupported);
    }
    if let Some(uv_tx) = guid(outer.field("uvTransactionId"))?
        && uv_tx != [0; 16]
    {
        return Err(Reject::Unsupported);
    }
    // The specification prose uses transactionid while its wire example uses
    // transactionId. Accept either documented spelling, never two identities.
    if outer.field("transactionId").is_some() && outer.field("transactionid").is_some() {
        return Err(Reject::Invalid);
    }
    guid(
        outer
            .field("transactionId")
            .or_else(|| outer.field("transactionid")),
    )
}
fn string(v: &Value) -> Result<String> {
    let s = v.text()?;
    if s.is_empty() || s.len() > 4096 || s.contains('\0') {
        return Err(Reject::Invalid);
    }
    Ok(s.into())
}
fn credentials(v: Option<&Value>) -> Result<Vec<Vec<u8>>> {
    let Some(v) = v else { return Ok(Vec::new()) };
    let list = v.array()?;
    if list.len() > 128 {
        return Err(Reject::Invalid);
    }
    list.iter()
        .map(|v| {
            v.fields(&["id", "type", "transports"])?;
            if v.required("type")?.text()? != "public-key" {
                return Err(Reject::Unsupported);
            }
            // The public native request cannot preserve a per-credential transport
            // constraint. Reject it rather than silently widening the authenticator.
            if uint(v.field("transports"), 0)? != 0 {
                return Err(Reject::Unsupported);
            }
            let id = v.required("id")?.bytes()?;
            if id.is_empty() || id.len() > 4096 {
                return Err(Reject::Invalid);
            }
            Ok(id.to_vec())
        })
        .collect()
}
impl Request {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let outer = cbor::decode(bytes)?;
        let command = outer.required("command")?.uint()?;
        if command == 6 || command == 8 {
            outer.fields(&[
                "command",
                "flags",
                "timeout",
                "transactionId",
                "transactionid",
                "thirdPartyPayment",
                "remoteWebAuthn",
                "filterHybridTransport",
                "authenticatorInfoLogoRequestType",
                "pluginAutofillScenarioSupported",
                "uvTransactionId",
                "browserInPrivateMode",
                "autoFill",
            ])?;
            let _ = validate_common_outer(&outer, false)?;
            if uint(outer.field("flags"), 0)? != 0 || uint(outer.field("timeout"), 0)? != 0 {
                return Err(Reject::Unsupported);
            }
            return Ok(if command == 6 {
                Self::PlatformAvailable
            } else {
                Self::ApiVersion
            });
        }
        if command == 7 {
            outer.fields(&[
                "command",
                "request",
                "flags",
                "timeout",
                "transactionId",
                "transactionid",
                "thirdPartyPayment",
                "remoteWebAuthn",
                "filterHybridTransport",
                "authenticatorInfoLogoRequestType",
                "pluginAutofillScenarioSupported",
                "uvTransactionId",
                "browserInPrivateMode",
                "autoFill",
            ])?;
            let _ = validate_common_outer(&outer, false)?;
            if uint(outer.field("flags"), 0)? != 0 || uint(outer.field("timeout"), 0)? != 0 {
                return Err(Reject::Unsupported);
            }
            return Ok(Self::Cancel {
                cancellation: guid(outer.field("request"))?.ok_or(Reject::Invalid)?,
            });
        }
        if command != 5 {
            return Err(Reject::Unsupported);
        }
        outer.fields(&[
            "command",
            "request",
            "flags",
            "timeout",
            "transactionId",
            "transactionid",
            "webAuthNPara",
            "clientDataJSON",
            "thirdPartyPayment",
            "remoteWebAuthn",
            "filterHybridTransport",
            "authenticatorInfoLogoRequestType",
            "pluginAutofillScenarioSupported",
            "uvTransactionId",
            "browserInPrivateMode",
            "autoFill",
        ])?;
        let transaction = validate_common_outer(&outer, true)?;
        let raw_timeout = uint(outer.field("timeout"), 60_000)?;
        let timeout_ms = if raw_timeout == 0 {
            60_000
        } else {
            raw_timeout
        };
        if timeout_ms > MAX_TIMEOUT_MS {
            return Err(Reject::Unsupported);
        }
        let parameters = outer.required("webAuthNPara")?;
        parameters.fields(&[
            "wnd",
            "attachment",
            "requireResident",
            "preferResident",
            "userVerification",
            "attestationPreference",
            "enterpriseAttestation",
            "cancellationId",
            "largeBlobSupport",
            "credLargeBlobOperation",
            "browserInPrivateMode",
            "autoFill",
        ])?;
        if flag(parameters.field("autoFill"))? {
            return Err(Reject::Unsupported);
        }
        let _ = flag(parameters.field("browserInPrivateMode"))?;
        for key in [
            "enterpriseAttestation",
            "largeBlobSupport",
            "credLargeBlobOperation",
        ] {
            if uint(parameters.field(key), 0)? != 0 {
                return Err(Reject::Unsupported);
            }
        }
        let attachment = uint(parameters.field("attachment"), 0)?;
        let verification = parameters.required("userVerification")?.uint()?;
        let raw_attestation = uint(parameters.field("attestationPreference"), 0)?;
        if attachment > 2 || !(1..=3).contains(&verification) || raw_attestation > 3 {
            return Err(Reject::Unsupported);
        }
        let attestation = if raw_attestation == 0 {
            1
        } else {
            raw_attestation
        };
        let flags = uint(outer.field("flags"), 0)?;
        let expected_uv = match verification {
            1 => 0x0040_0000,
            2 => 0x0080_0000,
            3 => 0x0100_0000,
            _ => unreachable!(),
        };
        if flags != 0 && flags != expected_uv {
            return Err(Reject::Unsupported);
        }
        let client_data = outer.required("clientDataJSON")?.bytes()?;
        if client_data.is_empty() || client_data.len() > MAX_CLIENT_DATA {
            return Err(Reject::Invalid);
        }
        let raw = outer.required("request")?.bytes()?;
        let Some((&kind, payload)) = raw.split_first() else {
            return Err(Reject::Invalid);
        };
        let kind = match kind {
            1 => OperationKind::Create,
            2 => OperationKind::Get,
            _ => return Err(Reject::Unsupported),
        };
        let ctap = cbor::decode(payload)?;
        let create = kind == OperationKind::Create;
        ctap.numbers(if create {
            &[1, 2, 3, 4, 5, 6, 7]
        } else {
            &[1, 2, 3, 4, 5]
        })?;
        let hash: [u8; 32] = Sha256::digest(client_data).into();
        if ctap.required_number(if create { 1 } else { 2 })?.bytes()? != hash {
            return Err(Reject::Invalid);
        }
        let mut cred_protect = None;
        if let Some(extensions) = ctap.number(if create { 6 } else { 4 }) {
            let ext_map = extensions.map()?;
            if !create {
                if !ext_map.is_empty() {
                    return Err(Reject::Unsupported);
                }
            } else {
                extensions.fields(&["credProtect"])?;
                if let Some(level) = extensions.field("credProtect") {
                    let level = level.uint()?;
                    if !(1..=3).contains(&level) {
                        return Err(Reject::Unsupported);
                    }
                    cred_protect = Some(level);
                }
            }
        }
        let rp = if create {
            let rp = ctap.required_number(2)?;
            rp.fields(&["id", "name"])?;
            string(rp.required("id")?)?
        } else {
            string(ctap.required_number(1)?)?
        };
        let origin = client_data_origin(client_data, &rp, create)?;
        let mut resident = if flag(parameters.field("preferResident"))? {
            2
        } else if flag(parameters.field("requireResident"))? {
            1
        } else {
            0
        };
        if let Some(options) = ctap.number(if create { 7 } else { 5 }) {
            options.fields(if create { &["rk", "uv"] } else { &["up", "uv"] })?;
            if let Some(uv) = options.field("uv")
                && uv.boolean()? != (verification == 1)
            {
                return Err(Reject::Unsupported);
            }
            if create {
                let rk = flag(options.field("rk"))?;
                if parameters.field("requireResident").is_none() && resident != 2 {
                    resident = u32::from(rk)
                } else if rk && resident == 0 {
                    return Err(Reject::Unsupported);
                }
            } else if options
                .field("up")
                .is_some_and(|v| v == &Value::Bool(false))
            {
                return Err(Reject::Unsupported);
            } else if let Some(up) = options.field("up") {
                up.boolean()?;
            }
        }
        let operation = if create {
            let user = ctap.required_number(3)?;
            user.fields(&["id", "name", "displayName"])?;
            let user_id = user.required("id")?.bytes()?.to_vec();
            if user_id.is_empty() || user_id.len() > 64 {
                return Err(Reject::Invalid);
            }
            let algorithms = ctap.required_number(4)?.array()?;
            if algorithms.is_empty() || algorithms.len() > 64 {
                return Err(Reject::Invalid);
            }
            let algorithms = algorithms
                .iter()
                .map(|p| {
                    p.fields(&["type", "alg"])?;
                    if p.required("type")?.text()? != "public-key" {
                        return Err(Reject::Unsupported);
                    }
                    let Value::Integer(alg) = p.required("alg")? else {
                        return Err(Reject::Invalid);
                    };
                    i32::try_from(*alg).map_err(|_| Reject::Invalid)
                })
                .collect::<Result<Vec<_>>>()?;
            Operation::Create {
                rp_name: string(ctap.required_number(2)?.required("name")?)?,
                user_id,
                user_name: string(user.required("name")?)?,
                display_name: string(user.required("displayName")?)?,
                algorithms,
                exclude: credentials(ctap.number(5))?,
                cred_protect,
            }
        } else {
            if resident != 0 || raw_attestation > 1 {
                return Err(Reject::Unsupported);
            }
            Operation::Get {
                allow: credentials(ctap.number(3))?,
            }
        };
        let caller_window = match parameters.field("wnd") {
            None | Some(Value::Null) => None,
            Some(wnd) => Some(wnd.u64()?),
        };
        Ok(Self::Authenticate(Box::new(Prepared {
            summary: Summary {
                kind,
                origin,
                rp_id: rp,
                request_sha256: Sha256::digest(bytes).into(),
                client_data_sha256: hash,
                timeout_ms,
            },
            cancellation: guid(parameters.field("cancellationId"))?,
            transaction,
            caller_window,
            client_data: client_data.to_vec(),
            options: Options {
                attachment,
                verification,
                attestation,
                resident,
            },
            operation,
        })))
    }
}

fn client_data_origin(bytes: &[u8], rp: &str, create: bool) -> Result<String> {
    // Known duplicate security fields are rejected by serde. Unknown client data
    // fields remain opaque signed bytes, as required by WebAuthn; not templates.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ClientData {
        r#type: String,
        challenge: String,
        origin: String,
        #[serde(default)]
        cross_origin: bool,
        top_origin: Option<String>,
    }
    let data: ClientData = serde_json::from_slice(bytes).map_err(|_| Reject::Invalid)?;
    if data.r#type
        != if create {
            "webauthn.create"
        } else {
            "webauthn.get"
        }
    {
        return Err(Reject::Invalid);
    }
    let challenge = URL_SAFE_NO_PAD
        .decode(&data.challenge)
        .map_err(|_| Reject::Invalid)?;
    if challenge.is_empty()
        || challenge.len() > 1024
        || URL_SAFE_NO_PAD.encode(&challenge) != data.challenge
    {
        return Err(Reject::Invalid);
    }
    if data.cross_origin || data.top_origin.is_some() {
        return Err(Reject::Unsupported);
    }
    // Parsing a localhost or registrable-suffix request is not permission: Policy
    // still decides localhost HTTP opt-in and exact-vs-interactive RP admission.
    crate::policy::validate_interactive_origin(&data.origin, rp, true)?;
    Ok(data.origin)
}

#[cfg(windows)]
impl Prepared {
    pub(crate) fn into_native(self) -> crate::NativeRequest {
        use anyremote_windows_webauthn as w;
        let attachment = match self.options.attachment {
            0 => w::Attachment::Any,
            1 => w::Attachment::Platform,
            2 => w::Attachment::CrossPlatform,
            _ => unreachable!(),
        };
        let user_verification = match self.options.verification {
            1 => w::UserVerification::Required,
            2 => w::UserVerification::Preferred,
            3 => w::UserVerification::Discouraged,
            _ => unreachable!(),
        };
        let timeout = std::time::Duration::from_millis(u64::from(self.summary.timeout_ms));
        match self.operation {
            Operation::Create {
                rp_name,
                user_id,
                user_name,
                display_name,
                algorithms,
                exclude,
                cred_protect,
            } => crate::NativeRequest::Create(w::CreateRequest {
                rp: w::RelyingParty {
                    id: self.summary.rp_id,
                    name: rp_name,
                },
                user: w::User {
                    id: user_id,
                    name: user_name,
                    display_name,
                },
                client_data_json: self.client_data,
                algorithms,
                options: w::CreationOptions {
                    attachment,
                    user_verification,
                    resident_key: match self.options.resident {
                        0 => w::ResidentKey::Discouraged,
                        1 => w::ResidentKey::Required,
                        2 => w::ResidentKey::Preferred,
                        _ => unreachable!(),
                    },
                    attestation: match self.options.attestation {
                        1 => w::Attestation::None,
                        2 => w::Attestation::Indirect,
                        3 => w::Attestation::Direct,
                        _ => unreachable!(),
                    },
                    credential_protection: cred_protect.map(|level| match level {
                        1 => w::CredentialProtection::UserVerificationOptional,
                        2 => w::CredentialProtection::UserVerificationOptionalWithCredentialIdList,
                        3 => w::CredentialProtection::UserVerificationRequired,
                        _ => unreachable!(),
                    }),
                    exclude_credentials: exclude,
                    timeout,
                },
            }),
            Operation::Get { allow } => crate::NativeRequest::Get(w::GetRequest {
                rp_id: self.summary.rp_id,
                client_data_json: self.client_data,
                allow_credentials: allow,
                user_verification,
                attachment,
                timeout,
            }),
        }
    }
}
