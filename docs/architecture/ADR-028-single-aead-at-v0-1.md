# ADR-028: One AEAD implementation at v0.1 - AES-256-GCM-SIV, agility kept in the format

| Field | Value |
| --- | --- |
| **Status** | Proposed |
| **Date** | 2026-12-27 |
| **Deciders** | @ICreateThunder |
| **Tags** | crypto, encryption, aead, supply-chain |
| **Supersedes** | (none - refines [ADR-022 §A](ADR-022-pluggable-aead.md), [§C](ADR-022-pluggable-aead.md), [§D](ADR-022-pluggable-aead.md), [§E](ADR-022-pluggable-aead.md), [§G](ADR-022-pluggable-aead.md), its Consequences and Notes; the dual-version rule for AAD changes in [ADR-023 §B](ADR-023-dek-lifecycle-rotation.md), once, and the random source named in [ADR-023 §C](ADR-023-dek-lifecycle-rotation.md); and the AEAD wording of [ADR-001 §D](ADR-001-platform.md)) |

## Context

[ADR-022](ADR-022-pluggable-aead.md) ships three AEADs in `flight-academy-store`: AES-256-GCM-SIV (`0x01`, default), ChaCha20-Poly1305 (`0x02`) and AES-256-GCM (`0x03`), with the default for new writes selectable per deployment through `FA_DEFAULT_AEAD`. It gives three forces: nonce-misuse resistance, software performance on CPUs without AES instructions, and algorithm agility. It also lists supply-chain hygiene as a force: "every algorithm shipped is one more audited dependency to defend".

As of 2026-12-27:

- No application code calls the store crate's field encryption, and no data-column ciphertext exists under any algorithm, in any deployment. The database crate uses the store to wrap DEKs; any wrapped DEK uses `0x01` with the [ADR-023 §C](ADR-023-dek-lifecycle-rotation.md) wrap AAD, which this ADR leaves unchanged.
- The three cipher implementations are near-identical files; `aead/gcm.rs` and `aead/gcm_siv.rs` differ only in type names.
- Agility is carried by the algorithm-ID byte in the envelope and the `AeadCipher` trait ([ADR-022 §B](ADR-022-pluggable-aead.md), [§D](ADR-022-pluggable-aead.md)), not by the number of implementations shipped.
- The next major line of the RustCrypto AEAD crates (`aead` 0.6, `aes-gcm-siv` 0.12) builds on `rand_core` 0.10, which no longer provides `OsRng`; the operating system's generator is reached through `getrandom` 0.4. [ADR-022 §G](ADR-022-pluggable-aead.md) and [ADR-023 §C](ADR-023-dek-lifecycle-rotation.md) name `rand_core::OsRng`.

Measured cost per `encrypt` call, release build on a desktop x86_64 CPU with AES-NI and carry-less multiply, cipher initialised once, 58-byte AAD, RustCrypto `aes-gcm-siv` 0.11.1, `chacha20poly1305` 0.10.1 and `aes-gcm` 0.10.3. "Software AES" is the same build with `--cfg aes_force_soft --cfg polyval_force_soft`, which disables the AES and carry-less-multiply instructions.

| Payload | GCM-SIV, hardware AES | GCM-SIV, software AES | ChaCha20-Poly1305 | AES-GCM, software AES |
| --- | --- | --- | --- | --- |
| 64 B | 0.36 us | 3.78 us | 1.34 us | 1.14 us |
| 1,024 B | 0.96 us | 11.56 us | 1.80 us | 10.20 us |
| 16,384 B | 10.60 us | 140.55 us | 9.94 us | 136.27 us |

Field-level payloads (names, certificate numbers, brand settings) are at the small end of this table. Documents and attachments are stored as objects and are outside field encryption.

## Decision

**Ship one AEAD implementation, AES-256-GCM-SIV (`0x01`), for field encryption and DEK wrapping; remove the ChaCha20-Poly1305 and AES-256-GCM implementations and the `FA_DEFAULT_AEAD` setting; keep the algorithm-ID byte and every reserved ID unchanged. The `AeadCipher` trait takes a fixed 32-byte key, the registry holds the shipped ciphers and names the one write cipher, each field of the data AAD is length-prefixed, and random bytes come from the operating system through `getrandom`.**

### A. Shipped set

| Algo ID | Algorithm | Status |
| --- | --- | --- |
| `0x00` | format-error sentinel | never assigned (unchanged) |
| `0x01` | AES-256-GCM-SIV (RFC 8452) | **shipped; the only algorithm for new writes** |
| `0x02` | ChaCha20-Poly1305 (RFC 8439) | reserved; not shipped |
| `0x03` | AES-256-GCM | reserved; not shipped |
| `0x04`-`0x06` | XChaCha20-Poly1305, AEGIS-256, Ascon-128a | reserved, as in [ADR-022 §A](ADR-022-pluggable-aead.md) |
| `0xFF` | do-not-use sentinel | never assigned (unchanged) |

Reserved IDs keep their meaning so that a future implementation claims the ID [ADR-022](ADR-022-pluggable-aead.md) already gave it. A ciphertext carrying a reserved but unshipped ID fails with `UnknownAlgorithm`, as any unregistered ID does today.

### B. No per-deployment algorithm choice

Replaces [ADR-022 §E](ADR-022-pluggable-aead.md). The write algorithm is fixed in code. A choice between algorithms returns only when a second one ships, and then as a field of the application configuration struct, not an environment variable read inside the library.

### C. Conditions for shipping a second algorithm

ChaCha20-Poly1305 is the first candidate. It ships, as a trait implementation registered under `0x02` with no format or schema change, when either of these is recorded:

1. a measured field-decryption cost on a supported self-host platform without AES instructions that is a material part of request latency on a real page; or
2. a field-encryption use with payloads large enough that the software-AES column above dominates.

[ADR-022 §F](ADR-022-pluggable-aead.md) forward migration applies unchanged once two algorithms exist.

### D. Vulnerability response

Replaces the response in [ADR-022](ADR-022-pluggable-aead.md)'s Notes, which switches the write default by configuration. With one algorithm the response is a release: ship the replacement as a trait implementation under its reserved ID, make it the write algorithm, and run the [ADR-022 §F](ADR-022-pluggable-aead.md) sweep to re-encrypt existing ciphertexts. ChaCha20-Poly1305 under `0x02` is the prepared candidate.

[ADR-022](ADR-022-pluggable-aead.md)'s Consequences that rely on a per-deployment choice (the configuration surface in its Negative list, self-host portability through ChaCha20-Poly1305 in its Positive list) are withdrawn; §C states how portability returns if it is needed.

### E. Data AAD encoding

Refines [ADR-022 §C](ADR-022-pluggable-aead.md), which binds a ciphertext to `record_kind || ":" || record_id || ":" || column_name`. The binding and its purpose are unchanged; the encoding is:

```text
envelope_version (1) || algo_id (1) || dek_version (4, big-endian) || nonce_len (1)
|| len(record_kind) (4, big-endian) || record_kind (UTF-8)
|| len(record_id)   (4, big-endian) || record_id   (UTF-8)
|| len(column_name) (4, big-endian) || column_name (UTF-8)
```

Each field carries its byte length, so no two different `(record_kind, record_id, column_name)` triples encode to the same bytes, whatever characters the values contain. The envelope version stays `0x02`. [ADR-023 §B](ADR-023-dek-lifecycle-rotation.md) expects a change of AAD shape to bump the envelope version and keep reading the old one; that rule is set aside for this change only, because no data-column ciphertext exists under the earlier encoding. A later AAD change follows ADR-023 §B.

The key-wrap AAD of [ADR-023 §C](ADR-023-dek-lifecycle-rotation.md) is unchanged. Its only variable-length field, `record_kind`, sits between fixed-length parts, so it already decodes one way. Its `"dek-wrap:"` prefix still keeps a wrapped DEK from being accepted as a data ciphertext, whose AAD starts with the envelope version byte.

### F. Trait and registry

Refines [ADR-022 §D](ADR-022-pluggable-aead.md):

- `AeadCipher::encrypt` and `decrypt` take the key as `&[u8; 32]`. The shipped algorithm uses a 256-bit key, so a wrong-length key is a compile error, not a runtime one. Nonces stay 12 bytes for `0x01`. An algorithm with another key size (Ascon-128a, reserved, takes 128 bits) changes the trait when it ships.
- The cipher registry is built with the shipped ciphers and has two uses: look up a cipher by the algorithm ID read from a header, and return the single write cipher. With one algorithm and no per-deployment choice (§B), there is no default to configure.
- On decrypt, the algorithm ID is looked up before any key is resolved, so a reserved but unshipped ID fails with `UnknownAlgorithm` without touching key storage.

### G. Random source

Refines [ADR-022 §G](ADR-022-pluggable-aead.md) and the random source named in [ADR-023 §C](ADR-023-dek-lifecycle-rotation.md). Nonces, data-encryption keys and key-wrap nonces are drawn from the operating system's cryptographic generator through `getrandom`. The generator is the one `OsRng` wrapped; only the Rust interface changes. As before, no nonce counter state is held by the application.

## Consequences

### Positive

- One cipher crate to audit and upgrade instead of three; the `aead` 0.6 migration touches `aes-gcm-siv` only.
- Every ciphertext is nonce-misuse-resistant; AES-256-GCM, whose 96-bit nonce reuse exposes the authentication key, is not available to select.
- About 130 lines of duplicated cipher code and the environment-variable read inside the library are removed.
- The test matrix drops from three algorithms to one.
- A wrong-length key cannot reach a cipher (§F), and the data AAD decodes one way only (§E).
- `getrandom` 0.4 is already in the dependency tree, so §G adds no crate.

### Negative

- Self-hosted deployments on CPUs without AES instructions pay the software-AES cost: about ten times the hardware cost per field on the CPU measured.
- An operator cannot switch algorithms by configuration; doing so needs a release.

### Neutral

- The envelope format and the key-wrap format and AAD ([ADR-022 §B](ADR-022-pluggable-aead.md), [ADR-023](ADR-023-dek-lifecycle-rotation.md)) are unchanged. The data AAD keeps the same fields in a length-prefixed encoding (§E); no data-column ciphertext exists under the old one.
- [ADR-001 §D](ADR-001-platform.md)'s original AES-256-GCM choice now reads as a reserved ID, not a shipped algorithm.

## Alternatives considered

### Alternative - keep all three, as in ADR-022

Rejected: two implementations with no callers and no data ciphertexts, each a dependency to keep current, and one of them (AES-256-GCM) weaker against nonce reuse than the default.

This reverses ADR-022's headline decision and the alternative it rejected ("Stay with AES-256-GCM only"), not one section. ADR-022 named the condition for doing so: "only if the supply-chain cost of three impls vs one proved load-bearing in practice". That condition is now met. Moving to `aead` 0.6 and `rand_core` 0.10 would have to be done three times, for two ciphers nothing calls; the measurements above show ChaCha20-Poly1305's advantage at field sizes is microseconds, and only without AES instructions. ADR-022's agility argument is kept: the algorithm-ID byte, the reserved IDs and the trait remain, and §C and §D say how a second algorithm returns. Accepted ADRs are not edited, so the reversal is recorded here.

### Alternative - ship GCM-SIV and ChaCha20-Poly1305

Rejected for now: on the measurements above ChaCha20-Poly1305 wins only without AES instructions, and by microseconds at field sizes. §C states when to add it.

### Alternative - ChaCha20-Poly1305 or XChaCha20-Poly1305 as the single algorithm

Rejected: neither is nonce-misuse-resistant, and both are slower than GCM-SIV on hardware with AES instructions, which is the hosted platform. [ADR-022](ADR-022-pluggable-aead.md) already rejected XChaCha20-Poly1305 as the single algorithm.

## References

### Related ADRs

- [ADR-001 §D](ADR-001-platform.md) - envelope encryption.
- [ADR-022 §A/§B/§C/§D/§E/§F/§G](ADR-022-pluggable-aead.md) - refined here.
- [ADR-023 §B](ADR-023-dek-lifecycle-rotation.md) - envelope version rule, set aside once by §E.
- [ADR-023 §C](ADR-023-dek-lifecycle-rotation.md) - DEK wrapping, also GCM-SIV; its wrap AAD is unchanged and its random source is refined by §G.

### External documentation

- RFC 8452: AES-GCM-SIV.
- RFC 8439: ChaCha20 and Poly1305.
- RustCrypto [AEADs](https://github.com/RustCrypto/AEADs) - `aes_force_soft` / `polyval_force_soft` configuration flags used for the software-AES measurements.
- [`getrandom`](https://docs.rs/getrandom) - interface to the operating system's random number generator.

## Notes

The benchmark ran 2026-11-22 from a scratch crate outside the repository: each algorithm encrypted a payload of the given size repeatedly with a fixed key and nonce and the mean time per call is reported. A Raspberry Pi 4-class board, a plausible self-host target without ARMv8 crypto extensions, was not measured; condition 1 in §C expects such a measurement before ChaCha20-Poly1305 ships.
