//! The Solana pieces the tools need, small enough to read whole: addresses, program-derived
//! addresses, keypairs, and version 0 transactions without lookup tables. A transaction comes out
//! byte for byte as @solana/kit, which the rehearsal of 2026-12-05 ran on, lays it out: the tests
//! hold kit's own output for the URI update.

use std::cmp::Ordering;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use curve25519_dalek::edwards::CompressedEdwardsY;
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};

use crate::util::read_keypair_bytes;

pub type Pubkey = [u8; 32];

pub const COMPUTE_BUDGET: &str = "ComputeBudget111111111111111111111111111111";

/// An address's 32 bytes, refusing anything else as kit's address() does.
pub fn decode_address(address: &str) -> Result<Pubkey> {
    if !(32..=44).contains(&address.len()) {
        bail!(
            "Expected base58-encoded address string of length in the range [32, 44]. Actual length: {}.",
            address.len()
        );
    }
    let bytes = bs58::decode(address)
        .into_vec()
        .map_err(|_| anyhow!("{address}: not a base58-encoded address"))?;
    let length = bytes.len();
    bytes.try_into().map_err(|_| anyhow!("Expected base58-encoded address to decode to a byte array of length 32. Actual length: {length}."))
}

pub fn encode_address(bytes: &[u8]) -> String {
    bs58::encode(bytes).into_string()
}

/// The program-derived address of `seeds` under `program`: the first bump, from 255 down, whose
/// hash is not a point on the ed25519 curve.
pub fn find_program_address(seeds: &[&[u8]], program: &Pubkey) -> Result<Pubkey> {
    for bump in (0..=u8::MAX).rev() {
        let mut hasher = Sha256::new();
        for seed in seeds {
            hasher.update(seed);
        }
        hasher.update([bump]);
        hasher.update(program);
        hasher.update(b"ProgramDerivedAddress");
        let hash: Pubkey = hasher.finalize().into();
        if CompressedEdwardsY(hash).decompress().is_none() {
            return Ok(hash);
        }
    }
    bail!("no program-derived address off the curve")
}

/// An ed25519 keypair, as `solana-keygen` writes them.
pub struct Keypair {
    key: SigningKey,
    pub pubkey: Pubkey,
    pub address: String,
}

impl Keypair {
    /// Reads a Solana CLI keypair file and zeroes the bytes it read.
    pub fn read(file: &Path) -> Result<Keypair> {
        let mut bytes = read_keypair_bytes(file)?;
        let keypair = Keypair::from_bytes(&bytes).with_context(|| file.display().to_string());
        bytes.fill(0);
        keypair
    }

    /// The 64 bytes of a keypair: the secret key, then the public key, which must be its own.
    pub fn from_bytes(bytes: &[u8]) -> Result<Keypair> {
        let mut array: [u8; 64] = bytes
            .try_into()
            .map_err(|_| anyhow!("a keypair is 64 bytes"))?;
        let key = SigningKey::from_keypair_bytes(&array)
            .map_err(|_| anyhow!("the public key is not the secret key's"));
        array.fill(0);
        let key = key?;
        let pubkey = key.verifying_key().to_bytes();
        Ok(Keypair {
            key,
            pubkey,
            address: encode_address(&pubkey),
        })
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.key.sign(message).to_bytes()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountMeta {
    pub pubkey: Pubkey,
    pub signer: bool,
    pub writable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    pub program: Pubkey,
    pub accounts: Vec<AccountMeta>,
    pub data: Vec<u8>,
}

/// The compute-budget instruction that caps a transaction's compute units.
pub fn set_compute_unit_limit(units: u32) -> Instruction {
    let mut data = vec![2];
    data.extend(units.to_le_bytes());
    compute_budget(data)
}

/// The compute-budget instruction that sets the priority fee, in micro-lamports a compute unit.
pub fn set_compute_unit_price(micro_lamports: u64) -> Instruction {
    let mut data = vec![3];
    data.extend(micro_lamports.to_le_bytes());
    compute_budget(data)
}

fn compute_budget(data: Vec<u8>) -> Instruction {
    Instruction {
        program: decode_address(COMPUTE_BUDGET).expect("a valid address"),
        accounts: Vec::new(),
        data,
    }
}

pub struct Signed {
    /// The fee payer's signature, which names the transaction.
    pub signature: String,
    /// The transaction as sendTransaction takes it, before base64.
    pub wire: Vec<u8>,
}

/// A version 0 transaction of `instructions`, paid for and signed by `payer` alone.
pub fn sign_v0(
    payer: &Keypair,
    instructions: &[Instruction],
    blockhash: &Pubkey,
) -> Result<Signed> {
    let (message, signers) = compile_v0(&payer.pubkey, instructions, blockhash);
    if signers != 1 {
        bail!("only the fee payer can sign here, and {signers} accounts must");
    }
    let signature = payer.sign(&message);
    let mut wire = Vec::with_capacity(1 + 64 + message.len());
    short_vec(&mut wire, 1);
    wire.extend(signature);
    wire.extend(message);
    Ok(Signed {
        signature: encode_address(&signature),
        wire,
    })
}

/// A version 0 message without lookup tables, and how many of its accounts sign. Its accounts go
/// in kit's order: the fee payer, then signers before the rest, writable before read-only, and by
/// address within each; an account used more than once gets every role it was given.
pub fn compile_v0(
    payer: &Pubkey,
    instructions: &[Instruction],
    blockhash: &Pubkey,
) -> (Vec<u8>, usize) {
    let mut accounts = vec![AccountMeta {
        pubkey: *payer,
        signer: true,
        writable: true,
    }];
    let mut add = |pubkey: Pubkey, signer: bool, writable: bool| match accounts
        .iter_mut()
        .find(|a| a.pubkey == pubkey)
    {
        Some(account) => {
            account.signer |= signer;
            account.writable |= writable;
        }
        None => accounts.push(AccountMeta {
            pubkey,
            signer,
            writable,
        }),
    };
    for instruction in instructions {
        add(instruction.program, false, false);
        for account in &instruction.accounts {
            add(account.pubkey, account.signer, account.writable);
        }
    }
    accounts[1..].sort_by(|a, b| {
        b.signer
            .cmp(&a.signer)
            .then(b.writable.cmp(&a.writable))
            .then_with(|| kit_order(&encode_address(&a.pubkey), &encode_address(&b.pubkey)))
    });
    let signers = accounts.iter().filter(|a| a.signer).count();
    let readonly_signers = accounts.iter().filter(|a| a.signer && !a.writable).count();
    let readonly = accounts.iter().filter(|a| !a.signer && !a.writable).count();
    let index = |pubkey: &Pubkey| {
        accounts
            .iter()
            .position(|a| a.pubkey == *pubkey)
            .expect("every account was added") as u8
    };

    let mut message = vec![0x80, signers as u8, readonly_signers as u8, readonly as u8];
    short_vec(&mut message, accounts.len());
    for account in &accounts {
        message.extend(account.pubkey);
    }
    message.extend(blockhash);
    short_vec(&mut message, instructions.len());
    for instruction in instructions {
        message.push(index(&instruction.program));
        short_vec(&mut message, instruction.accounts.len());
        message.extend(instruction.accounts.iter().map(|a| index(&a.pubkey)));
        short_vec(&mut message, instruction.data.len());
        message.extend(&instruction.data);
    }
    short_vec(&mut message, 0); // no address lookup tables
    (message, signers)
}

/// The order of kit's address comparator, Intl.Collator("en", { caseFirst: "lower" }), on base58:
/// by letter ignoring case, digits first, then lower case first where only case differs.
fn kit_order(a: &str, b: &str) -> Ordering {
    a.to_ascii_lowercase()
        .cmp(&b.to_ascii_lowercase())
        .then_with(|| {
            let first = a.bytes().zip(b.bytes()).find(|(x, y)| x != y);
            first.map_or(Ordering::Equal, |(x, _)| {
                if x.is_ascii_lowercase() {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            })
        })
}

/// Solana's compact-u16 length prefix.
fn short_vec(out: &mut Vec<u8>, mut n: usize) {
    loop {
        let byte = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    use super::*;
    use crate::chain::{
        TOKEN_METADATA,
        tests::{NEW_URI, PGG_METADATA, account},
        update_uri_data,
    };

    // Made with @solana/kit 8.6.0 and scripts/chain.mjs before the port: the key from the seed
    // 1, 2, …, 32, a made-up blockhash, and the URI update for Piggy Girl Gang #1310.
    const SIGNER: &str = "9C6hybhQ6Aycep9jaUnP6uL9ZYvDjUp1aSkFWPUFJtpj";
    const BLOCKHASH: &str = "EWmDvi3hhz86LYi2NcD6YUp18DeeB5gDkwJzde3MgF9A";
    const METADATA: &str = "EeXZ1TeLuBTfDh3VA1uMx1b7WD13984Pf28xQ7fZE3gM";
    const KIT: [(u64, &str, &str); 2] = [
        (
            0,
            "2gd5pXPwn8JhDaSeC6FAw7SvXtGibx5DbK55J3oyHMTeWaJ3egeqe8g8Fjhh5uELtXpUET4zgAukey9WEFWicgZf",
            "AVQvhE8+sBnaV6+c67lplmUDMkZJ2OSsX3I+kXko8EWnuB0f9RZ7owKq6Wh25ymnRJRMcCZsZ6Cgb+4YsIQvawqAAQACBHm1Vi6P5lT5QHixEuipi6eQH4U65pW+1+DjkQutBJZkysT3D0+Zo+10SAFTu8X0K13QzIMjWlUkaHfW0uyUJvoDBkZv5SEXMv/srbpyw5vnvIzlu8X3EmssQ5s6QAAAAAtwZbHj0XxFOJ1Sf2sEw81YuGxzGqD9tUm20bwD+ClGyMfGxcTDwsHAv769vLu6ubi3trW0s7KxsK+urayrqqkCAgAFAsivAAADAgEA6wEPASAAAAAjMTMxMAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAoAAABQR0cAAAAAAAAAYwAAAGh0dHBzOi8vYXNzZXRzLnBpZ2d5Z2FuZy5uZXQvcGlnZ3ktZ2lybC1nYW5nL2pzb24vRGsxY0pBQVlQTWE2WTM5UXMzMUpvOEVvZlRKcUpGRkU2MkZYRGR0eVJRbU4uanNvbvQBAQIAAAAF0eou407HJX5T+nfso4yatSVRmxO6H9lJAPG7xLw+wAEAXsC+hfKsYGvnYN8krI3Y41zyhVyGKvBeZbg89l0bKBoAZAAAAAAAAA==",
        ),
        (
            200_000,
            "3E1KgSY9LtWbF3kypmAsGdiy69kJb46Wp3BiZaa41rhawSJZyUApnF6wGVh2Fh9x9cvfuwfi4xoHSRUuPFVAegAn",
            "AW8/3rPoYpr5XuWkY7LFak7syFgyc3uum7amcztHbxmIUe+BA+liYZ5ptfAFqHmWWuL3jP74ra9CcrLiUYkktguAAQACBHm1Vi6P5lT5QHixEuipi6eQH4U65pW+1+DjkQutBJZkysT3D0+Zo+10SAFTu8X0K13QzIMjWlUkaHfW0uyUJvoDBkZv5SEXMv/srbpyw5vnvIzlu8X3EmssQ5s6QAAAAAtwZbHj0XxFOJ1Sf2sEw81YuGxzGqD9tUm20bwD+ClGyMfGxcTDwsHAv769vLu6ubi3trW0s7KxsK+urayrqqkDAgAFAsivAAACAAkDQA0DAAAAAAADAgEA6wEPASAAAAAjMTMxMAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAoAAABQR0cAAAAAAAAAYwAAAGh0dHBzOi8vYXNzZXRzLnBpZ2d5Z2FuZy5uZXQvcGlnZ3ktZ2lybC1nYW5nL2pzb24vRGsxY0pBQVlQTWE2WTM5UXMzMUpvOEVvZlRKcUpGRkU2MkZYRGR0eVJRbU4uanNvbvQBAQIAAAAF0eou407HJX5T+nfso4yatSVRmxO6H9lJAPG7xLw+wAEAXsC+hfKsYGvnYN8krI3Y41zyhVyGKvBeZbg89l0bKBoAZAAAAAAAAA==",
        ),
    ];

    fn test_keypair() -> Keypair {
        let seed: [u8; 32] = std::array::from_fn(|i| i as u8 + 1);
        let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        Keypair::from_bytes(&[seed, public].concat()).unwrap()
    }

    #[test]
    fn the_uri_update_signs_byte_for_byte_as_kit_did() {
        let signer = test_keypair();
        assert_eq!(signer.address, SIGNER);
        let blockhash: Pubkey = std::array::from_fn(|i| 200 - i as u8);
        assert_eq!(encode_address(&blockhash), BLOCKHASH);
        let update = Instruction {
            program: decode_address(TOKEN_METADATA).unwrap(),
            accounts: vec![
                AccountMeta {
                    pubkey: decode_address(METADATA).unwrap(),
                    signer: false,
                    writable: true,
                },
                AccountMeta {
                    pubkey: signer.pubkey,
                    signer: true,
                    writable: false,
                },
            ],
            data: update_uri_data(&account(PGG_METADATA), NEW_URI).unwrap(),
        };
        for (priority, signature, wire) in KIT {
            let mut instructions = vec![set_compute_unit_limit(45_000)];
            if priority > 0 {
                instructions.push(set_compute_unit_price(priority));
            }
            instructions.push(update.clone());
            let signed = sign_v0(&signer, &instructions, &blockhash).unwrap();
            assert_eq!(STANDARD.encode(&signed.wire), wire, "priority {priority}");
            assert_eq!(signed.signature, signature);
        }
    }

    #[test]
    fn a_keypair_must_hold_its_own_public_key() {
        let signer = test_keypair();
        let mut bytes = [[7u8; 32], signer.pubkey].concat();
        assert!(Keypair::from_bytes(&bytes).is_err());
        bytes.truncate(40);
        assert!(Keypair::from_bytes(&bytes).is_err());
    }

    #[test]
    fn addresses_are_32_bytes_of_base58() {
        assert!(decode_address(TOKEN_METADATA).is_ok());
        assert!(decode_address("not an address at all, not at all!").is_err());
        assert!(decode_address("1111111111111111111111111111111111").is_err()); // 34 ones: 34 zero bytes
        assert_eq!(encode_address(&[0; 32]), "11111111111111111111111111111111");
    }

    #[test]
    fn kit_orders_addresses_by_letter_then_lower_case_first() {
        assert_eq!(kit_order(COMPUTE_BUDGET, TOKEN_METADATA), Ordering::Less);
        assert_eq!(kit_order("abc", "ABD"), Ordering::Less);
        assert_eq!(kit_order("abc", "Abc"), Ordering::Less);
        assert_eq!(kit_order("9zz", "a11"), Ordering::Less);
    }

    #[test]
    fn short_vec_is_compact_u16() {
        let encode = |n| {
            let mut out = Vec::new();
            short_vec(&mut out, n);
            out
        };
        assert_eq!(encode(0), [0]);
        assert_eq!(encode(127), [0x7f]);
        assert_eq!(encode(128), [0x80, 0x01]);
        assert_eq!(encode(16_384), [0x80, 0x80, 0x01]);
    }
}
