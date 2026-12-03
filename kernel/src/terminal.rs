//! Terminal: el teclado (lo que llega por el puerto serie) para una sola
//! cell, por un canal con el contrato `terminal`
//! (`nsos_contract::protocols::terminal`, `Contract.terminal` en el modelo).
//!
//! El kernel tiene el lado servidor. Un hilo del kernel mira el UART cada
//! [`POLL_NS`]: lo que llegó va en un mensaje `Keys`, sin esperar; si la cola
//! de la cell está llena, se descarta (la regla de los flujos: una punta
//! manda sin bloquear). Los mensajes `Out` de la cell se escriben tal cual en
//! la consola, sin el prefijo `[nombre]` que pone `debug_log`: escribir sin
//! prefijo es algo que solo puede la cell que tiene la terminal. Lo que
//! llega fuera de protocolo se descarta (y sus capacidades se sueltan).
//!
//! Que solo esa cell lea el teclado lo da el modelo de capacidades: el
//! extremo del cliente se le entrega a ella al crearla y nadie más lo tiene
//! (`System.no_forging`).

use crate::cell::{Endpoint, QueuedMsg};
use crate::sched;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use nsos_abi::msg::{MsgHeader, MAX_DATA};
use nsos_abi::Error;
use nsos_contract::protocols::terminal;
use nsos_contract::Msg;

/// Cada cuánto se mira el UART (las teclas no generan interrupciones).
const POLL_NS: u64 = 10_000_000;

/// Teclas descartadas porque la cell no las sacaba de la cola.
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Teclas descartadas desde el arranque.
#[allow(dead_code)]
pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// El hilo de la terminal terminó: la cell cerró su extremo y todo lo que
/// mandó ya está en la consola.
static DONE: AtomicBool = AtomicBool::new(false);

/// ¿Terminó la terminal (y escribió todo lo que mandó la cell)?
pub fn done() -> bool {
    DONE.load(Ordering::Acquire)
}

/// Arranca el hilo de la terminal con el lado del kernel del canal.
pub fn start(ep: Arc<Endpoint>) {
    sched::spawn_daemon("terminal", move || {
        run(ep);
        DONE.store(true, Ordering::Release);
    });
}

fn run(ep: Arc<Endpoint>) {
    let mut buf = [0u8; MAX_DATA];
    loop {
        // Teclas: sin esperar; si no entran, se descartan.
        let n = crate::console::read_input(&mut buf);
        if n > 0 {
            let header = MsgHeader {
                label: terminal::Keys::LABEL,
                data_len: n as u16,
                ..MsgHeader::default()
            };
            let mut data = [0u8; MAX_DATA];
            data[..n].copy_from_slice(&buf[..n]);
            match ep.send_with(false, || Ok(QueuedMsg::new(header, data, Vec::new()))) {
                Ok(()) => {}
                Err(Error::PeerClosed) => return,
                Err(_) => {
                    DROPPED.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
        }
        // Salida: todo lo que haya.
        loop {
            match ep.try_recv(false) {
                Ok(m) => {
                    let len = m.header.data_len as usize;
                    if m.header.label == terminal::Out::LABEL
                        && m.header.cap_count == 0
                        && len <= MAX_DATA
                    {
                        while !crate::console::log_or_wait(&[&m.data[..len]]) {
                            crate::arch::yield_now();
                        }
                    }
                }
                Err(Error::PeerClosed) => return,
                Err(_) => break,
            }
        }
        sched::wake_at(crate::arch::time::now_ns() + POLL_NS);
        sched::block_current();
        crate::arch::yield_now();
    }
}
