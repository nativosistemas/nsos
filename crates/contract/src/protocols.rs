//! Contratos de los protocolos del sistema.
//!
//! Cada uno está también en el modelo (`verification/lean/Nsos/Contract.lean`)
//! con la misma tabla; el test `contract_model` lo exige.

use crate::abi::msg::labels;
use crate::{contract, Bytes, Endpoint, Mem, RO, RW};

contract! {
    /// `ping` ↔ `pong` (y `bench` ↔ `pong`): eco, transferencia de un canal
    /// y despedida.
    ///
    /// `NewChannel` espera la respuesta `Adopted`. La versión anterior del
    /// protocolo volvía directo a `Ready` y el control la rechaza: el
    /// cliente podía mandar `NewChannel` sin límite y llenar la cola de
    /// `pong` (`Contract.echoOld_unbounded`).
    pub contract echo {
        messages {
            /// Pedido de eco.
            Echo(1) {
                /// Texto a devolver.
                data: Bytes<224>,
            },
            /// Respuesta a `Echo`.
            EchoReply(2) {
                /// El mismo texto.
                data: Bytes<224>,
            },
            /// El cliente le pasa al servidor un extremo de un canal `note`.
            NewChannel(100) {
                /// El extremo del servidor (se mueve).
                side: Endpoint<note::server::Start>,
            },
            /// El servidor terminó la conversación por el canal recibido.
            Adopted(101) {},
            /// Fin: el servidor termina.
            Bye(999) {},
        }
        start Ready;
        client Ready { Echo => Waiting, NewChannel => Adopting, Bye => End }
        server Waiting { EchoReply => Ready }
        server Adopting { Adopted => Ready }
        end End;
    }
}

contract! {
    /// El canal que `ping` le pasa a `pong` por `echo::NewChannel`: una
    /// nota y su acuse.
    pub contract note {
        messages {
            /// Texto del cliente.
            Note(0) {
                /// El texto.
                text: Bytes<224>,
            },
            /// Respuesta del servidor.
            Ack(2) {
                /// El texto de la respuesta.
                text: Bytes<224>,
            },
        }
        start Start;
        client Start { Note => Waiting }
        server Waiting { Ack => End }
        end End;
    }
}

contract! {
    /// Servicio `contador` (`cliente` ↔ `contador-v1`/`v2`): cada `Inc`
    /// incrementa y se contesta con el valor y la versión que atendió.
    pub contract counter {
        messages {
            /// Pedido: incrementar.
            Inc(1) {},
            /// Respuesta.
            Count(2) {
                /// Valor del contador después de incrementar.
                count: u64,
                /// Versión del servidor que atendió.
                version: u32,
            },
        }
        start Serving;
        client Serving { Inc => Waiting }
        server Waiting { Count => Serving }
    }
}

contract! {
    /// Actualización en vivo, supervisor (cliente) ↔ versión vieja
    /// (servidor). Modelo: `Upgrade.lean` y `UpgradeContract.lean`.
    ///
    /// La vieja entrega estado y extremo del cliente y **espera** la
    /// decisión: `Commit` (termina) o `Rollback` (retoma con lo que vuelve).
    pub contract handover {
        messages {
            /// Dejá de atender y entregá el estado.
            Prepare(labels::UPGRADE_PREPARE) {},
            /// El estado serializado y el extremo del cliente.
            State(labels::UPGRADE_STATE) {
                /// Objeto con el estado (escribible: es del servicio).
                state: Mem<RW>,
                /// Extremo del cliente, con los pedidos encolados.
                service: Endpoint<counter::server::Serving>,
            },
            /// La nueva aceptó: terminá.
            Commit(labels::UPGRADE_COMMIT) {},
            /// La nueva rechazó o se cayó: retomá con esto.
            Rollback(labels::UPGRADE_ROLLBACK) {
                /// El mismo objeto de estado.
                state: Mem<RW>,
                /// El extremo del cliente.
                service: Endpoint<counter::server::Serving>,
            },
        }
        start Serving;
        client Serving { Prepare => Handing }
        client Deciding { Commit => End, Rollback => Serving }
        server Handing { State => Deciding }
        end End;
    }
}

contract! {
    /// Actualización en vivo, supervisor (cliente) ↔ versión nueva
    /// (servidor). También lo usan `origen` → `enlace` y `enlace` →
    /// `destino` en la migración, varias veces por el mismo canal: por eso
    /// un rechazo vuelve a `Start`.
    ///
    /// El estado viaja **de solo lectura** (`Mem<RO>`): la versión nueva
    /// puede validarlo pero no dañarlo, así que un rechazo o una caída dejan
    /// el original intacto.
    pub contract restore {
        messages {
            /// El estado (solo lectura), el extremo del cliente y un modo
            /// (el nombre de la versión en la migración; `caer` para
            /// `contador-roto`).
            Restore(labels::UPGRADE_RESTORE) {
                /// Copia de solo lectura del estado.
                state: Mem<RO>,
                /// Extremo del cliente.
                service: Endpoint<counter::server::Serving>,
                /// Datos libres.
                mode: Bytes<64>,
            },
            /// Aceptó: se queda con el servicio.
            Accept(labels::UPGRADE_ACCEPT) {},
            /// Rechazó: devuelve lo que recibió sin usarlo.
            Reject(labels::UPGRADE_REJECT) {
                /// La copia de solo lectura del estado.
                state: Mem<RO>,
                /// Extremo del cliente.
                service: Endpoint<counter::server::Serving>,
            },
        }
        start Start;
        client Start { Restore => Deciding }
        server Deciding { Accept => End, Reject => Start }
        end End;
    }
}

contract! {
    /// Almacén, por la **raíz** de un dueño (`escritor`, `curioso` ↔
    /// `almacen`). Etiquetas de `nsos_store::proto`. Modelo:
    /// `Store.lean` y `StoreContract.lean`.
    ///
    /// `Open` no tiene campo de dueño: el almacén lo toma de la raíz por la
    /// que llega el pedido, nunca del mensaje (`Store.rw_handle_from_owner`).
    pub contract store_root {
        messages {
            /// Abrir el objeto `name` del dueño de esta raíz.
            Open(10) {
                /// `nsos_store::proto::OPEN_WRITE` pide escritura.
                flags: u8,
                /// Nombre (1 a 31 bytes, sin ceros).
                name: Bytes<31>,
            },
            /// Abierto: datos del objeto y su handle.
            Opened(11) {
                /// Versión actual (0: todavía no existe).
                version: u64,
                /// Largo en bytes.
                len: u32,
                /// Si el handle permite escribir.
                write: bool,
                /// El handle: un canal que da acceso a este objeto y a nada más.
                handle: Endpoint<store_obj::client::Idle>,
            },
            /// No se pudo.
            Fail(99) {
                /// Código (`nsos_store::proto::E_*`).
                code: u32,
                /// Versión actual, si viene al caso.
                version: u64,
            },
        }
        start Ready;
        client Ready { Open => Opening }
        server Opening { Opened => Ready, Fail => Ready }
    }
}

contract! {
    /// Almacén, por un **handle** (quien lo tenga ↔ `almacen`).
    ///
    /// `Read` y `Write` llevan el búfer del cliente (`Mem<RW>`) y **toda**
    /// respuesta a ellos lo devuelve, también la de error (`FailMem`): el
    /// cliente tipado siempre lo recupera. Por eso hay dos errores con la
    /// misma etiqueta, cada uno en sus estados.
    pub contract store_obj {
        messages {
            /// Datos del objeto.
            Stat(12) {},
            /// Respuesta a `Stat`.
            Info(13) {
                /// Versión actual.
                version: u64,
                /// Largo en bytes.
                len: u32,
                /// Si este handle permite escribir.
                write: bool,
            },
            /// Leer el objeto en el búfer.
            Read(14) {
                /// Búfer (el almacén escribe en él).
                buf: Mem<RW>,
            },
            /// Respuesta a `Read`: los datos están al principio del búfer.
            Data(15) {
                /// Versión leída.
                version: u64,
                /// Bytes leídos.
                len: u32,
                /// El búfer, de vuelta.
                buf: Mem<RW>,
            },
            /// Escribir los primeros `len` bytes del búfer.
            Write(16) {
                /// Versión que se espera encontrar (`ANY_VERSION`: cualquiera;
                /// 0: que no exista).
                expected: u64,
                /// Bytes a escribir.
                len: u32,
                /// Búfer con los datos.
                buf: Mem<RW>,
            },
            /// Respuesta a `Write`.
            Written(17) {
                /// Versión nueva.
                version: u64,
                /// El búfer, de vuelta.
                buf: Mem<RW>,
            },
            /// Un handle nuevo de **solo lectura** al mismo objeto.
            DupRo(18) {},
            /// Respuesta a `DupRo`.
            Opened(11) {
                /// Versión actual.
                version: u64,
                /// Largo en bytes.
                len: u32,
                /// Siempre `false`.
                write: bool,
                /// El handle nuevo.
                handle: Endpoint<client::Idle>,
            },
            /// Error de un pedido sin búfer.
            Fail(99) {
                /// Código.
                code: u32,
                /// Versión actual, si viene al caso.
                version: u64,
            },
            /// Error de un pedido con búfer: lo devuelve.
            FailMem(99) {
                /// Código.
                code: u32,
                /// Versión actual, si viene al caso.
                version: u64,
                /// El búfer, de vuelta.
                buf: Mem<RW>,
            },
        }
        start Idle;
        client Idle { Stat => Asking, Read => Reading, Write => Writing, DupRo => Duping }
        server Asking { Info => Idle, Fail => Idle }
        server Reading { Data => Idle, FailMem => Idle }
        server Writing { Written => Idle, FailMem => Idle }
        server Duping { Opened => Idle, Fail => Idle }
    }
}

contract! {
    /// Prueba del almacén: `escritor` (cliente) le pasa a `curioso`
    /// (servidor) un handle de solo lectura a su objeto, y `curioso`
    /// contesta si todo salió como se esperaba.
    pub contract store_share {
        messages {
            /// El handle de solo lectura.
            Share(1) {
                /// Handle (se mueve).
                handle: Endpoint<store_obj::client::Idle>,
            },
            /// Resultado de las pruebas de `curioso`.
            Verdict(2) {
                /// `true` si todo fue como se esperaba.
                ok: bool,
            },
        }
        start Start;
        client Start { Share => Waiting }
        server Waiting { Verdict => End }
        end End;
    }
}

contract! {
    /// Consola virtio (`hola` ↔ `virtcon`): texto y cuántos bytes salieron.
    pub contract console {
        messages {
            /// Texto a transmitir.
            Write(1) {
                /// El texto.
                text: Bytes<224>,
            },
            /// Se transmitió.
            Written(2) {
                /// Bytes transmitidos.
                n: u32,
            },
        }
        start Ready;
        client Ready { Write => Writing }
        server Writing { Written => Ready }
    }
}

contract! {
    /// Disco virtio (`almacen` ↔ `virtblk`). Los datos van por el búfer que
    /// comparten (lo reparte el kernel); por el canal, solo los pedidos. Un
    /// sector son 512 bytes. `Info` es pedido y respuesta con la misma
    /// etiqueta, en estados distintos.
    pub contract block {
        messages {
            /// Geometría del disco.
            Info(1) {},
            /// Respuesta a `Info`.
            Geometry(1) {
                /// Sectores del disco.
                sectors: u64,
                /// Si el disco tiene caché (y `Flush` hace algo).
                flush: bool,
                /// Tamaño del búfer compartido, en sectores.
                buf_sectors: u32,
            },
            /// Leer `count` sectores desde `sector` al principio del búfer.
            Read(2) {
                /// Primer sector.
                sector: u64,
                /// Cantidad.
                count: u32,
            },
            /// Escribir lo que hay al principio del búfer.
            Write(3) {
                /// Primer sector.
                sector: u64,
                /// Cantidad.
                count: u32,
            },
            /// Que todo lo escrito quede en el disco.
            Flush(5) {},
            /// Respuesta a `Read`, `Write` y `Flush`.
            Done(4) {
                /// 0 = bien, 1 = error del dispositivo, 2 = pedido inválido.
                status: u8,
            },
        }
        start Ready;
        client Ready { Info => Asking, Read => Busy, Write => Busy, Flush => Busy }
        server Asking { Geometry => Ready }
        server Busy { Done => Ready }
    }
}

contract! {
    /// Red virtio (`enlace` ↔ `virtnet`): un **flujo**. Los paquetes van y
    /// vienen sin pedido ni respuesta, así que no hay cota de mensajes en
    /// vuelo (`Contract.stream_unbounded`). `virtnet` entrega lo que llega
    /// con `try_send` y descarta si la cola del enlace está llena, como una
    /// placa de red con el anillo lleno: así nunca se bloquean los dos a la
    /// vez esperándose.
    pub stream net {
        messages {
            /// Paquete para mandar a la red.
            Send(1) {
                /// El paquete.
                packet: Bytes<224>,
            },
            /// Paquete que llegó de la red.
            Recv(2) {
                /// El paquete.
                packet: Bytes<224>,
            },
        }
        client sends { Send }
        server sends { Recv }
    }
}

contract! {
    /// La cell de consola (`consola`) ↔ el kernel: un flujo. El kernel
    /// manda lo que se teclea en el puerto serie; la cell manda texto que el
    /// kernel escribe tal cual en la consola, sin el prefijo `[nombre]` de
    /// `debug_log`. El kernel nunca espera al mandar: si la cola está llena,
    /// descarta las teclas (`Contract.terminal_is_stream`).
    pub stream terminal {
        messages {
            /// Bytes que llegaron del teclado (del puerto serie).
            Keys(1) {
                /// Los bytes, tal cual.
                data: Bytes<224>,
            },
            /// Texto para la consola.
            Out(2) {
                /// El texto, tal cual.
                data: Bytes<224>,
            },
        }
        client sends { Out }
        server sends { Keys }
    }
}

contract! {
    /// La cell `red` ↔ el driver `virtnet`: tramas Ethernet crudas (un
    /// flujo). Las tramas van sin el FCS, de hasta 1514 bytes, en pedazos
    /// que entran en un mensaje (`nsos_link::frag`: número de pedazo,
    /// etiqueta de la trama). Al empezar, el driver manda la MAC del
    /// dispositivo. El driver nunca espera al mandar: si la cola de `red`
    /// está llena, el pedazo se pierde y `red` descarta la trama entera
    /// (`Contract.eth`).
    pub stream eth {
        messages {
            /// Un pedazo de una trama para mandar.
            Tx(1) {
                /// Número de pedazo y `frag::LAST`.
                part: u8,
                /// Etiqueta de la trama.
                tag: u16,
                /// Los bytes (cabecera Ethernet incluida, en el primero).
                frame: Bytes<221>,
            },
            /// Un pedazo de una trama que llegó.
            Rx(2) {
                /// Número de pedazo y `frag::LAST`.
                part: u8,
                /// Etiqueta de la trama.
                tag: u16,
                /// Los bytes.
                frame: Bytes<221>,
            },
            /// La MAC del dispositivo.
            Mac(3) {
                /// La dirección.
                mac: [u8; 6],
            },
        }
        client sends { Tx }
        server sends { Rx, Mac }
    }
}

contract! {
    /// Un cliente ↔ la cell `red`: pedir conexiones TCP, resolver nombres
    /// por DNS y preguntar la configuración, de a un pedido (`Contract.tcp`). Cada conexión es un canal
    /// `tcp_data` aparte, que llega en `Connected`.
    pub contract tcp {
        messages {
            /// Conectarse a `addr:port` (IPv4).
            Connect(1) {
                /// Dirección IPv4.
                addr: [u8; 4],
                /// Puerto.
                port: u16,
            },
            /// La conexión está establecida.
            Connected(2) {
                /// El extremo del cliente de la conexión.
                data: Endpoint<tcp_data::client::Open>,
            },
            /// No se pudo conectar.
            Refused(3) {
                /// Por qué (`Error` del ABI).
                code: u32,
            },
            /// La dirección IPv4 de un nombre (`nsos.ar`), por DNS.
            Resolve(4) {
                /// Servidor DNS al que preguntar; `0.0.0.0` es el de la
                /// configuración (el que dio DHCP).
                server: [u8; 4],
                /// El nombre, en ASCII: letras, dígitos, `-` y `.` (va al
                /// final: `Bytes` toma el resto del mensaje).
                name: Bytes<200>,
            },
            /// La dirección del nombre.
            Resolved(5) {
                /// Dirección IPv4.
                addr: [u8; 4],
            },
            /// No se pudo resolver.
            Unresolved(6) {
                /// Por qué: `0` si el servidor no lo conoce o no contestó, o
                /// un `Error` del ABI (`InvalidArgs`: nombre inválido;
                /// `Unsupported`: no hay servidor DNS; `TimedOut`: no hay
                /// dirección todavía).
                code: u32,
            },
            /// Pedir la configuración de red que tiene `red`.
            Info(7) {},
            /// La configuración de red.
            Config(8) {
                /// Dirección IPv4 (ceros si todavía no hay).
                addr: [u8; 4],
                /// Largo del prefijo.
                prefix: u8,
                /// Puerta de enlace (ceros si no hay).
                gateway: [u8; 4],
                /// Servidor de nombres (ceros si no hay).
                dns: [u8; 4],
                /// De dónde salió la dirección: `NONE`, `DHCP`
                /// o `FIXED` de [`tcp_source`].
                source: u8,
                /// De dónde salió el servidor de nombres (los mismos
                /// valores).
                dns_source: u8,
            },
        }
        start Ready;
        client Ready { Connect => Connecting, Resolve => Resolving, Info => Asking }
        server Connecting { Connected => Ready, Refused => Ready }
        server Resolving { Resolved => Ready, Unresolved => Ready }
        server Asking { Config => Ready }
    }
}

/// De dónde salió un dato de [`tcp::Config`].
pub mod tcp_source {
    /// Todavía no hay (por ejemplo, esperando DHCP).
    pub const NONE: u8 = 0;
    /// Del servidor DHCP.
    pub const DHCP: u8 = 1;
    /// Fijo, de la línea de comandos del kernel (`ip=`, `dns=`).
    pub const FIXED: u8 = 2;
}

contract! {
    /// Una conexión TCP (un flujo, `Contract.tcpData`). `red` manda sin
    /// esperar: lo que no entra en la cola del cliente queda en el búfer de
    /// la conexión y TCP frena al otro lado, así no se pierde nada. Cerrar
    /// el canal cierra la conexión, y `red` lo cierra cuando el otro lado
    /// termina.
    pub stream tcp_data {
        messages {
            /// Bytes para mandar.
            Send(1) {
                /// Los bytes.
                data: Bytes<224>,
            },
            /// Bytes que llegaron.
            Recv(2) {
                /// Los bytes.
                data: Bytes<224>,
            },
        }
        client sends { Send }
        server sends { Recv }
    }
}

contract! {
    /// La cell `ssh` ↔ la consola: la clave del servidor SSH (`known_hosts`,
    /// ver `docs/ssh.md`). La cell `ssh` parsea lo que manda el servidor, así
    /// que no decide: manda el SHA-256 de la clave y espera la respuesta. La
    /// consola mira su tabla (y, si la máquina no está, le pregunta a la
    /// persona) y contesta (`KnownHosts.check`). Un pedido por vez
    /// (`Contract.hostkey`).
    pub contract hostkey {
        messages {
            /// La clave que presentó el servidor.
            Check(1) {
                /// SHA-256 de la clave pública en formato de cable (lo que
                /// muestra `ssh-keygen -l`).
                hash: [u8; 32],
                /// El algoritmo (`ssh-ed25519`), para mostrarlo; va al
                /// final: `Bytes` toma el resto del mensaje.
                kind: Bytes<32>,
            },
            /// Seguir con la conexión.
            Accept(2) {},
            /// Cortar sin mandar nada más.
            Reject(3) {},
        }
        start Ready;
        client Ready { Check => Checking }
        server Checking { Accept => Ready, Reject => Ready }
    }
}
