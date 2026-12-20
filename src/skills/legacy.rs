//! Fingerprints for unmarked skill trees from v0.11.x and the pre-migration CLI.
//! Each SHA-256 covers sorted relative paths, a NUL, and each file's binary SHA-256.
//! Extra files, edited references and links do not match.
pub(super) const LEGACY: &[(&str, &str)] = &[
    ("cuttle-admin", "529f5afa7a41080c6c99fe6bc6af89fa21ca56059cdc150cfcf9aebc43d9e09a"),
    ("cuttle-benchmark", "3cb4e4acc339d0efe5604c50a8a996c7cfda21fc9d5b9a451956bc4056da15f4"),
    ("cuttle-dream", "3cd2f9c673a2cb45068702a1f63174d4d1106a5a7d39b5bcb7211285d693fa74"),
    ("cuttle-dream", "44ffae87363f53952468ab1541778d76338684684568ff8dd10b3a75e63ac739"),
    ("cuttle-setup", "aa8a3eebb24296f5ef1577809e6ef09e6dea36c8dfd9b98b0f6da56f23e69ee3"),
    ("cuttle-swarm", "4d5988c6e90002a4818dc9ca46090b0f598d5beb76f9d36f5490365e62dc4e77"),
    ("cuttle-swarm", "565db043efdf1a4bcb854881d679be5ca8c1cfc08bd5ca04c6463482203b044d"),
    ("cuttle-swarm", "88f1c3dfe6ae46df63276b2e0762a2aa62eca2dc9c1dc5f1f32e9793a7722bfd"),
    ("cuttle-swarm", "ba56c0b659d56a0053eb9e2b4e634505becd8484344bd25ef7e5ad3372f3e11d"),
    ("cuttle-troubleshoot", "ff531b1cb1758fc19b124c7d22dc989e84f171bd97672e653dfdc4a2edc838f4"),
];
