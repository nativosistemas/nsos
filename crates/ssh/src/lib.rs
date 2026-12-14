//! Cliente SSH de la cell `ssh` (ver `docs/ssh.md`), sobre
//! [sunset](https://github.com/mkj/sunset): sin E/S propia y sin heap, así
//! se prueba en el host contra un servidor de `sunset` en memoria.
//!
//! * [`session`]: la sesión (clave del servidor, contraseña, shell).
//! * [`fingerprint`]: la huella de la clave, como OpenSSH.
//! * [`known_hosts`]: las claves de servidores que la persona aceptó.
//! * [`escape`]: `~.` para cortar.
//!
//! Sin la característica `session` (que trae `sunset`) quedan la huella,
//! `known_hosts` y el escape: lo que usa la consola.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod escape;
pub mod fingerprint;
pub mod known_hosts;
#[cfg(feature = "session")]
pub mod session;

#[cfg(feature = "session")]
pub use session::{End, Session, Term};
