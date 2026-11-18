use semver::Version;
use std::sync::LazyLock;

/// Build identity for display; independent of the protocol and session version.
pub const BALVR_GIT_COMMIT: &str = env!("BALVR_GIT_COMMIT");

pub static BALVR_VERSION: LazyLock<Version> =
    LazyLock::new(|| Version::parse(env!("CARGO_PKG_VERSION")).unwrap());

/// 64-bit FNV-1a. Server and client exchange these IDs, so the algorithm must be fixed and stay
/// identical across toolchains and platforms (unlike `DefaultHasher`, which is unspecified).
pub fn hash_string(string: &str) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    string.bytes().fold(FNV_OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

pub fn is_nightly() -> bool {
    BALVR_VERSION.build.contains("nightly")
}

pub fn is_stable() -> bool {
    BALVR_VERSION.pre.is_empty() && !is_nightly()
}

// Semver compatible versions will produce the same protocol ID. Protocol IDs are not ordered
// As a convention, encode/decode the protocol ID bytes as little endian.
// Only the major version and the prerelease tag take part in the protocol ID.
pub fn protocol_id() -> String {
    if BALVR_VERSION.pre.is_empty() {
        BALVR_VERSION.major.to_string()
    } else {
        format!("{}-{}", BALVR_VERSION.major, BALVR_VERSION.pre)
    }
}

pub fn protocol_id_u64() -> u64 {
    hash_string(&protocol_id())
}

// deprecated
pub fn is_version_compatible(other_version: &Version) -> bool {
    let protocol_string = if other_version.pre.is_empty() {
        other_version.major.to_string()
    } else {
        format!("{}-{}", other_version.major, other_version.pre)
    };

    protocol_id_u64() == hash_string(&protocol_string)
}

#[cfg(test)]
mod tests {
    #[test]
    fn wire_hash_uses_fnv1a_64() {
        assert_eq!(super::hash_string("foobar"), 0x8594_4171_f739_67e8);
    }
}
