# Usage Guide: fibre_tls

How to give a rustls client or server the hybrid post-quantum key exchange X25519MLKEM768 on the ring provider.

## Table of Contents

* [Core Concepts](#core-concepts)
* [Quick Start](#quick-start)
  * [A Client](#a-client)
  * [A Server](#a-server)
* [Choosing a Provider](#choosing-a-provider)
* [Adding the Group to Your Own Provider](#adding-the-group-to-your-own-provider)
* [Checking the Agreed Group](#checking-the-agreed-group)
* [Error Handling](#error-handling)

## Core Concepts

* **Key exchange group**: the algorithm client and server use in a TLS 1.3 handshake to agree a shared secret. rustls calls it a `SupportedKxGroup`.
* **X25519MLKEM768**: a hybrid group that runs X25519 and ML-KEM-768 together and joins both secrets. An attacker has to break both.
* **ML-KEM-768**: the NIST post-quantum key encapsulation mechanism from FIPS 203. fibre_tls takes it from libcrux.
* **Key share**: the public value a client sends for a group in its ClientHello. The hybrid share is 1,216 bytes.
* **secp384r1 share beside the hybrid**: the client also sends a P-384 share, so a server without the hybrid can agree P-384 straight away.
* **HelloRetryRequest**: a server's reply when the client sent no share for any group the server accepts. It costs a round trip.
* **Crypto provider**: rustls's bundle of algorithms, a `CryptoProvider`. Its `kx_groups` list is the order the client offers groups in.
* **Stack scrub**: overwriting the stack an operation used after it returns, so secrets left in dead frames do not survive.

## Quick Start

### A Client

```rust
use std::sync::Arc;

fn client_config() -> Result<rustls::ClientConfig, rustls::Error> {
  let mut roots = rustls::RootCertStore::empty();
  roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
  Ok(
    rustls::ClientConfig::builder_with_provider(fibre_tls::crypto_provider())
      .with_safe_default_protocol_versions()?
      .with_root_certificates(roots)
      .with_no_client_auth(),
  )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
  let config = Arc::new(client_config()?);
  let connection = rustls::ClientConnection::new(config, "example.com".try_into()?)?;
  // Drive `connection` over a TcpStream with rustls::Stream, as with any rustls client.
  Ok(())
}
```

### A Server

```rust
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};

fn server_config(chain: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>) -> Result<Arc<rustls::ServerConfig>, rustls::Error> {
  let config = rustls::ServerConfig::builder_with_provider(fibre_tls::crypto_provider())
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(chain, key)?;
  Ok(Arc::new(config))
}
```

A server on this provider agrees X25519MLKEM768 with a client that offers it and falls back to secp384r1, X25519 or ring's other groups with one that does not.

## Choosing a Provider

Two providers are ready to use. Both are built once and shared, so each call is a cheap `Arc` clone.

```rust
let hybrid = fibre_tls::crypto_provider();
let classical = fibre_tls::classical_crypto_provider();
```

| Provider | Groups, in the order offered |
|---|---|
| `crypto_provider()` | X25519MLKEM768, secp384r1, X25519, then ring's other groups |
| `classical_crypto_provider()` | secp384r1, X25519, then ring's other groups |

Use `crypto_provider()` by default. Use `classical_crypto_provider()` where post-quantum is switched off, such as behind a setting:

```rust
let provider = if post_quantum { fibre_tls::crypto_provider() } else { fibre_tls::classical_crypto_provider() };
let builder = rustls::ClientConfig::builder_with_provider(provider);
```

Pick `classical_crypto_provider()` over `rustls::crypto::ring::default_provider()`. It keeps secp384r1 first and X25519 second on every rustls version, while ring's default order changed in rustls 0.23.48. A client sends a share for secp384r1 only, so a server without P-384 answers with a HelloRetryRequest.

## Adding the Group to Your Own Provider

`X25519MLKEM768` is a plain rustls `SupportedKxGroup`. Put it in any provider's `kx_groups`:

```rust
use std::sync::Arc;

let mut provider = rustls::crypto::ring::default_provider();
provider.kx_groups.insert(0, fibre_tls::X25519MLKEM768);
let provider = Arc::new(provider);
```

Keep classical groups in the list for servers without the hybrid. By default a client sends a share for the first of them beside the hybrid.

## Checking the Agreed Group

The connection reports the group once the handshake is done:

```rust
if let Some(group) = connection.negotiated_key_exchange_group() {
  println!("key exchange: {:?}", group.name());
}
```

`rustls::NamedGroup::X25519MLKEM768` means the hybrid was agreed. `HandshakeKind::FullWithHelloRetryRequest` from `connection.handshake_kind()` means the server needed a second ClientHello.

## Error Handling

fibre_tls has no error type of its own. A failed exchange returns a `rustls::Error`, which aborts the handshake and reaches the caller through rustls as usual.

```rust
match connection.process_new_packets() {
  Ok(_) => {}
  Err(rustls::Error::PeerMisbehaved(rustls::PeerMisbehaved::InvalidKeyShare)) => {
    // The peer's share had the wrong length or an ML-KEM key that failed validation.
  }
  Err(rustls::Error::FailedToGetRandomBytes) => {
    // ring's random source failed while making a key pair or encapsulating.
  }
  Err(other) => return Err(other.into()),
}
```
