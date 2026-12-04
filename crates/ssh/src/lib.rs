//! Cliente SSH de la cell `ssh` (ver `docs/ssh.md`), sobre
//! [sunset](https://github.com/mkj/sunset): sin E/S propia y sin heap, así
//! se prueba en el host contra un servidor de `sunset` en memoria.
//!
//! * [`session`]: la sesión (clave del servidor, contraseña, shell).
//! * [`fingerprint`]: la huella de la clave, como OpenSSH.
//! * [`escape`]: `~.` para cortar.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod escape;
pub mod fingerprint;
pub mod session;

pub use session::{End, Session, Term};
