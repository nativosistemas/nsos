import Nsos

/-!
# Generador de trazas para los tests de Rust

Ejecuta el modelo de `CSpace` con secuencias pseudoaleatorias (deterministas)
de operaciones y escribe, para cada una, el resultado que predice el modelo.
`crates/kcore/tests/model_traces.rs` repite las mismas operaciones sobre la
`CSpace` real y exige resultados idénticos (handles, errores, derechos, len).

También genera `crates/contract/tests/data/contract_model.trace`: el
veredicto de `Contract.check` sobre contratos al azar y las tablas de los
contratos de `nsos_contract::protocols`. `crates/contract/tests/contract_model.rs`
exige que la `const fn` `check` de Rust dé lo mismo y que las tablas que
genera la macro sean estas.

Y genera `crates/kcore/tests/data/ipc_model.trace`: escenarios de varias
cells con canales, ejecutados con `Sys.step` (syscalls de canal, bloqueo y
recolección). `crates/kcore/tests/ipc_model.rs` los repite sobre la
`CSpace`, las colas de `nsos_kcore::channel` y el recolector de
`nsos_kcore::ipc_gc` reales, y exige el mismo resultado y el mismo estado
después de cada paso.

Uso: `lake exe tracegen <cspace.trace> [<contract.trace> [<ipc.trace>]]`
-/

open Nsos

/-- Generador congruencial (determinista, igual en cualquier máquina). -/
structure Rng where
  state : UInt64

def Rng.next (g : Rng) : Nat × Rng :=
  let s := g.state * 6364136223846793005 + 1442695040888963407
  ((s >>> 33).toNat, ⟨s⟩)

abbrev GenM := StateT Rng (StateT (Array String) IO)

def rand (n : Nat) : GenM Nat := do
  let (x, g) := (← get).next
  set g
  return if n = 0 then 0 else x % n

def emit (line : String) : GenM Unit := do
  liftM (m := StateT (Array String) IO) (modify (·.push line))

def errOr {β : Type} (r : Except Err β) (f : β → String) : String :=
  match r with
  | .error e => s!"err {e.name}"
  | .ok v => s!"ok {f v}"

def capStr (c : Cap Nat) : String := s!"{c.obj}:{c.rights.bits}"

def listStr {β : Type} (f : β → String) : List β → String
  | [] => "-"
  | l => ",".intercalate (l.map f)

/-- Elige un handle: casi siempre uno ya emitido (vivo o viejo), a veces uno
fabricado. -/
def pickHandle (pool : Array Nat) : GenM Nat := do
  let k ← rand 10
  if k < 8 && pool.size > 0 then
    return pool[← rand pool.size]!
  else if k = 8 then
    -- slot plausible con generación arbitraria
    return Handle.mk (1 + (← rand 12)) (← rand 4)
  else
    return [0, 4294967295, 1048576, 1, 2, 7][← rand 6]!

def randRights : GenM Nat := do
  match ← rand 4 with
  | 0 => return 511
  | 1 => return 64 + (← rand 512) % 448   -- con DUPLICATE la mayoría de las veces
  | _ => rand 512

def trace (limit len : Nat) : GenM Unit := do
  emit s!"T {limit}"
  let mut cs : CSpace Nat := CSpace.new limit
  let mut pool : Array Nat := #[]
  let mut obj := 1
  for _ in [0:len] do
    let k ← rand 100
    let line ←
      if k < 25 then do
        let r ← randRights
        let res := cs.insert ⟨obj, Rights.ofBits r⟩
        let l := s!"insert {obj} {r} => {errOr res (toString ·.2)}"
        obj := obj + 1
        if let .ok (cs', h) := res then cs := cs'; pool := pool.push h
        pure l
      else if k < 37 then do
        let h ← pickHandle pool
        pure s!"get {h} => {errOr (cs.get h) capStr}"
      else if k < 47 then do
        let h ← pickHandle pool
        let need ← rand 512
        pure s!"getw {h} {need} => {errOr (cs.getWith h (Rights.ofBits need)) capStr}"
      else if k < 60 then do
        let h ← pickHandle pool
        let res := cs.remove h
        if let .ok (cs', _) := res then cs := cs'
        pure s!"remove {h} => {errOr res (capStr ·.2)}"
      else if k < 75 then do
        let h ← pickHandle pool
        let mask ← rand 512
        let res := cs.dup h (Rights.ofBits mask)
        if let .ok (cs', h') := res then cs := cs'; pool := pool.push h'
        pure s!"dup {h} {mask} => {errOr res (toString ·.2)}"
      else if k < 85 then do
        let n ← rand 4
        let mut hs : List Nat := []
        for _ in [0:n] do hs := hs ++ [← pickHandle pool]
        let need := [32, 0, 1, 33][← rand 4]!
        let res := cs.removeAll hs (Rights.ofBits need)
        if let .ok (cs', _) := res then cs := cs'
        pure s!"removeall {need} {listStr toString hs} => {errOr res (listStr capStr ·.2)}"
      else if k < 95 then do
        let n ← rand 4
        let mut caps : List (Cap Nat) := []
        for _ in [0:n] do
          caps := caps ++ [⟨obj, Rights.ofBits (← randRights)⟩]
          obj := obj + 1
        let res := cs.insertAll caps
        if let .ok (cs', hs) := res then cs := cs'; pool := pool ++ hs.toArray
        pure s!"insertall {listStr capStr caps} => {errOr res (listStr toString ·.2)}"
      else if k < 98 then do
        let (cs', out) := cs.clear
        cs := cs'
        pure s!"clear => ok {listStr capStr out}"
      else do
        -- reuso intenso de un mismo slot
        let n ← rand 40
        let mut last := 0
        let mut ok := true
        for _ in [0:n] do
          match cs.insert ⟨obj, Rights.ofBits 3⟩ with
          | .ok (cs', h) =>
            match cs'.remove h with
            | .ok (cs'', _) => cs := cs''; last := h; pool := pool.push h
            | .error _ => ok := false
          | .error _ => ok := false
        pure s!"cycle {n} {obj} 3 => {if ok then s!"ok {last}" else "err NoMemory"}"
    emit s!"{line} len={cs.live}"

/-- Traza fija: después de 4096 reusos, el slot se retira y el handle original
sigue sin valer (la generación tiene 12 bits y no da la vuelta). -/
def wrapTrace : GenM Unit := do
  emit "T 4"
  emit "insert 1 3 => ok 1 len=1"
  let mut cs : CSpace Nat := CSpace.new 4
  if let .ok (cs', _) := cs.insert ⟨1, Rights.ofBits 3⟩ then cs := cs'
  if let .ok (cs', _) := cs.remove 1 then cs := cs'
  emit "remove 1 => ok 1:3 len=0"
  let mut last := 0
  for _ in [0:5000] do
    if let .ok (cs', h) := cs.insert ⟨2, Rights.ofBits 3⟩ then
      if let .ok (cs'', _) := cs'.remove h then cs := cs''; last := h
  emit s!"cycle 5000 2 3 => ok {last} len={cs.live}"
  let res := cs.insert ⟨3, Rights.ofBits 1⟩
  if let .ok (cs', _) := res then cs := cs'
  emit s!"insert 3 1 => {errOr res (toString ·.2)} len={cs.live}"
  emit s!"get 1 => {errOr (cs.get 1) capStr} len={cs.live}"

/-! ## Contratos -/

def dirStr : Contract.Dir → String
  | .ab => "ab"
  | .ba => "ba"

def transStr (c : Contract.Contract) : String :=
  " ".intercalate (c.trans.map fun t => s!"{t.src},{dirStr t.dir},{t.label},{t.dst}")

def checkStr (c : Contract.Contract) : String :=
  match Contract.check c with
  | some k => s!"some {k}"
  | none => "none"

/-- Un contrato al azar. Casi siempre respeta la dirección de cada estado y
no repite etiquetas, para que salgan tanto aceptados como rechazados. -/
def randContract : GenM Contract.Contract := do
  let ns := 1 + (← rand 5)
  let nt ← rand 7
  let mut dirs : Array Contract.Dir := #[]
  for _ in [0:ns] do
    dirs := dirs.push (if (← rand 2) = 0 then .ab else .ba)
  let mut ts : List Contract.Trans := []
  for _ in [0:nt] do
    let src ← rand ns
    let dir ← if (← rand 10) < 8 then pure dirs[src]! else
      pure (if (← rand 2) = 0 then .ab else .ba)
    let label ← rand 3
    let dst ← rand ns
    ts := ts ++ [⟨src, dir, label, dst⟩]
  return ⟨← rand ns, ts⟩

def contractTraces : GenM Unit := do
  emit "# Generado por `lake exe tracegen` (verification/lean). No editar a mano."
  emit "# C <inicio> <origen,dir,etiqueta,destino>... => some <cota> | none   (Contract.check)"
  emit "# F <inicio> <transiciones>... => true | false   (Contract.streamB, mismo contrato que la línea C anterior)"
  emit "# P <nombre> <inicio> <transiciones>...   (tablas de nsos_contract::protocols)"
  for c in [Contract.mixed, Contract.nondet, Contract.flood, Contract.echoOld,
            Contract.echo, Contract.note, Contract.counter, Contract.handover,
            Contract.restore, Contract.storeRoot, Contract.storeObj, Contract.storeShare,
            Contract.console, Contract.block, Contract.net, Contract.terminal,
            Contract.eth, Contract.tcp, Contract.tcpData, Contract.hostkey] do
    emit s!"C {c.start} {transStr c} => {checkStr c}"
    emit s!"F {c.start} {transStr c} => {Contract.streamB c}"
  for _ in [0:400] do
    let c ← randContract
    emit s!"C {c.start} {transStr c} => {checkStr c}"
    emit s!"F {c.start} {transStr c} => {Contract.streamB c}"
  emit s!"P echo {Contract.echo.start} {transStr Contract.echo}"
  emit s!"P note {Contract.note.start} {transStr Contract.note}"
  emit s!"P counter {Contract.counter.start} {transStr Contract.counter}"
  emit s!"P handover {Contract.handover.start} {transStr Contract.handover}"
  emit s!"P restore {Contract.restore.start} {transStr Contract.restore}"
  emit s!"P store_root {Contract.storeRoot.start} {transStr Contract.storeRoot}"
  emit s!"P store_obj {Contract.storeObj.start} {transStr Contract.storeObj}"
  emit s!"P store_share {Contract.storeShare.start} {transStr Contract.storeShare}"
  emit s!"P console {Contract.console.start} {transStr Contract.console}"
  emit s!"P block {Contract.block.start} {transStr Contract.block}"
  emit s!"P net {Contract.net.start} {transStr Contract.net}"
  emit s!"P terminal {Contract.terminal.start} {transStr Contract.terminal}"
  emit s!"P eth {Contract.eth.start} {transStr Contract.eth}"
  emit s!"P tcp {Contract.tcp.start} {transStr Contract.tcp}"
  emit s!"P tcp_data {Contract.tcpData.start} {transStr Contract.tcpData}"
  emit s!"P hostkey {Contract.hostkey.start} {transStr Contract.hostkey}"

/-! ## IPC: colas de canal, bloqueo y recolección (`Sys`) -/

def objStr : Obj → String
  | .endpoint p s => s!"{p}.{if s then 1 else 0}"

def ipcCapStr (c : Cap Obj) : String := s!"{objStr c.obj}:{c.rights.bits}"

def waitStr : Wait → String
  | .recv e => s!"r{objStr e}"
  | .send e => s!"s{objStr e}"

/-- Estado observable: quién está bloqueado y en qué extremo, el largo de
cada cola no vacía, los extremos cerrados y las capacidades vivas de cada
cell. -/
def sysStr (s : Sys) (ncells : Nat) : String :=
  let b := (List.range ncells).filterMap fun t =>
    (s.blocked t).map fun w => s!"{t}{waitStr w}"
  let q := s.endpoints.filterMap fun e =>
    match (s.queue e).length with
    | 0 => none
    | n => some s!"{objStr e}:{n}"
  let c := (s.endpoints.filter fun e => s.closed e).map objStr
  let n := s.cells.map fun cs => toString cs.live
  s!"b={listStr id b} q={listStr id q} c={listStr id c} n={",".intercalate n}"

/-- Una syscall: si falla, el estado no cambia. -/
def stepR (s : Sys) (a : Nat) (op : Op) : Sys × Except Err (List Nat) :=
  match s.step a op with
  | .ok (s', r) => (s', .ok r)
  | .error e => (s, .error e)

/-- `channel_send` del kernel: si la cola está llena y la cell espera, bajo
el mismo lock se anota (`waitSend`) y queda bloqueada. -/
def sendK (s : Sys) (a h l : Nat) (hs : List Nat) (w : Bool) : Sys × Except Err (List Nat) :=
  match s.step a (.send h l hs) with
  | .ok (s', r) => (s', .ok r)
  | .error .wouldBlock =>
    if w && (s.blocked a).isNone then
      match s.step a (.waitSend h) with
      | .ok (s', _) => (s', .error .wouldBlock)
      | .error _ => (s, .error .wouldBlock)
    else (s, .error .wouldBlock)
  | .error e => (s, .error e)

/-- `channel_recv` del kernel: sin mensajes y con el peer abierto, si la
cell espera, bajo el mismo lock se anota (`waitRecv`). -/
def recvK (s : Sys) (a h : Nat) (w : Bool) : Sys × Except Err (List Nat) :=
  match s.step a (.recv h) with
  | .ok (s', r) => (s', .ok r)
  | .error .wouldBlock =>
    if w && (s.blocked a).isNone then
      match s.step a (.waitRecv h) with
      | .ok (s', _) => (s', .error .wouldBlock)
      | .error _ => (s, .error .wouldBlock)
    else (s, .error .wouldBlock)
  | .error e => (s, .error e)

/-- El kernel pasa una capacidad de la cell `a` a la `b` (como `cell_spawn`
o `boot` en `Examples.lean`): primero entra en `b`, después sale de `a`. No
es una syscall de canal, así que no hay recolección. -/
def giveK (s : Sys) (a b h : Nat) : Sys × Except Err (List Nat) :=
  match s.cellAt a, s.cellAt b with
  | .ok ca, .ok cb =>
    match ca.get h with
    | .error e => (s, .error e)
    | .ok c =>
      match cb.insert c with
      | .error e => (s, .error e)
      | .ok (cb', h') =>
        match ca.remove h with
        | .ok (ca', _) => ({ s with cells := (s.cells.set b cb').set a ca' }, .ok [h'])
        | .error e => (s, .error e)
  | _, _ => (s, .error .badHandle)

/-- Qué capacidad nombra un handle (sin cambiar nada). -/
def infoK (s : Sys) (a h : Nat) : String :=
  match s.cellAt a with
  | .ok cs => errOr (cs.get h) ipcCapStr
  | .error e => s!"err {e.name}"

/-- `k` envíos sin capacidades ni espera, con etiquetas `l, l+1, …`, hasta
el primero que falla (para llenar una cola). -/
def fillK (s : Sys) (a h k l : Nat) : Sys × String := Id.run do
  let mut s := s
  for i in [0:k] do
    match s.step a (.send h (l + i) []) with
    | .ok (s', _) => s := s'
    | .error e => return (s, s!"err {e.name} {i}")
  return (s, s!"ok {k}")

/-- Las cells, sin canales, cada una con una CSpace de `limit` capacidades. -/
def initSys (ncells limit : Nat) : Sys :=
  { cells := List.replicate ncells (CSpace.new limit), queue := fun _ => [],
    closed := fun _ => false, nextPair := 0, recvWaiters := fun _ => [],
    sendWaiters := fun _ => [], blocked := fun _ => none, nextMsg := 0,
    fate := fun _ => .unsent, contract := fun _ => 0 }

/-- Operaciones de las trazas del IPC, como las hace el kernel. -/
inductive IOp where
  | create
  | dup (h mask : Nat)
  | drop (h : Nat)
  | give (b h : Nat)
  | send (h l : Nat) (hs : List Nat) (w : Bool)
  | fill (h k l : Nat)
  | recv (h : Nat) (w : Bool)
  | info (h : Nat)

def IOp.str : IOp → String
  | .create => "create"
  | .dup h m => s!"dup {h} {m}"
  | .drop h => s!"drop {h}"
  | .give b h => s!"give {b} {h}"
  | .send h l hs w => s!"send {h} {l} {listStr toString hs} {if w then 1 else 0}"
  | .fill h k l => s!"fill {h} {k} {l}"
  | .recv h w => s!"recv {h} {if w then 1 else 0}"
  | .info h => s!"info {h}"

def okList : Except Err (List Nat) → List Nat
  | .ok l => l
  | .error _ => []

/-- Ejecuta una operación de la cell `a`: el estado nuevo, qué cell recibió
qué handles nuevos y el resultado como texto. -/
def runIOp (s : Sys) (a : Nat) : IOp → Sys × (Nat × List Nat) × String
  | .create =>
    let (s', r) := stepR s a (.create 0)
    (s', (a, okList r), errOr r (listStr toString))
  | .dup h m =>
    let (s', r) := stepR s a (.dup h m)
    (s', (a, okList r), errOr r (listStr toString))
  | .drop h =>
    let (s', r) := stepR s a (.drop h)
    (s', (a, []), errOr r (listStr toString))
  | .give b h =>
    let (s', r) := giveK s a b h
    (s', (b, okList r), errOr r (listStr toString))
  | .send h l hs w =>
    let (s', r) := sendK s a h l hs w
    (s', (a, []), errOr r (listStr toString))
  | .fill h k l =>
    let (s', r) := fillK s a h k l
    (s', (a, []), r)
  | .recv h w =>
    let (s', r) := recvK s a h w
    match r with
    | .ok (l :: hs) => (s', (a, hs), s!"ok {l} {listStr toString hs}")
    | .ok [] => (s', (a, []), "ok")
    | .error e => (s', (a, []), s!"err {e.name}")
  | .info h => (s, (a, []), infoK s a h)

/-- Ejecuta y anota una operación. -/
def emitOp (s : Sys) (ncells a : Nat) (op : IOp) : GenM (Sys × Nat × List Nat) := do
  let (s', (who, hs), res) := runIOp s a op
  emit s!"{a} {op.str} => {res} | {sysStr s' ncells}"
  return (s', who, hs)

/-- Handles vivos de una lista de slots (el primero es el slot `i`). -/
def liveGo : Nat → List (Slot Obj) → List Nat
  | _, [] => []
  | i, sl :: rest =>
    match sl.cap with
    | some _ => Handle.mk i sl.gen :: liveGo (i + 1) rest
    | none => liveGo (i + 1) rest

/-- Handles vivos de la cell `a`. -/
def liveOf (s : Sys) (a : Nat) : Array Nat :=
  match s.cellAt a with
  | .ok cs => (liveGo 0 cs.slots).toArray
  | .error _ => #[]

/-- Handles vivos de la cell `a` a extremos con mensajes en su cola. -/
def withMsgs (s : Sys) (a : Nat) : Array Nat :=
  match s.cellAt a with
  | .ok cs =>
    ((liveGo 0 cs.slots).filter fun h =>
      match cs.get h with
      | .ok c => !(s.queue c.obj).isEmpty
      | .error _ => false).toArray
  | .error _ => #[]

/-- Un handle de la cell: casi siempre uno vivo; si no, uno que tuvo (quizás
viejo) o uno fabricado. -/
def pickH (live pool : Array Nat) : GenM Nat := do
  let k ← rand 10
  if k < 7 && live.size > 0 then
    return live[← rand live.size]!
  else
    pickHandle pool

/-- Un escenario: `ncells` cells con CSpaces de `limit` capacidades, sin
canales, y `len` operaciones al azar. -/
def ipcTrace (ncells limit len : Nat) : GenM Unit := do
  emit s!"I {ncells} {limit}"
  let mut s := initSys ncells limit
  let mut pools : Array (Array Nat) := (List.replicate ncells (#[] : Array Nat)).toArray
  let mut lab := 1
  for _ in [0:len] do
    -- Casi siempre una cell que no está bloqueada.
    let a0 ← rand ncells
    let r4 ← rand 4
    let a ← if (s.blocked a0).isSome && r4 != 0 then rand ncells else pure a0
    let k ← rand 100
    let live := liveOf s a
    let h ← pickH live pools[a]!
    let op ←
      if k < 10 then pure IOp.create
      else if k < 16 then do
        let bad ← rand 8
        let extra ← rand 100
        -- A veces bits que no son derechos (`InvalidArgs`).
        let mask ← if bad = 0 then pure (512 + extra) else randRights
        pure (IOp.dup h mask)
      else if k < 22 then pure (IOp.drop h)
      else if k < 30 then do
        let b0 ← rand ncells
        pure (IOp.give (if b0 = a then (a + 1) % ncells else b0) h)
      else if k < 58 then do
        let n := [0, 0, 0, 0, 1, 1, 1, 2, 3, 5][← rand 10]!
        let mut hs : List Nat := []
        for _ in [0:n] do hs := hs ++ [← pickH live pools[a]!]
        let w := (← rand 3) == 0
        let op := IOp.send h lab hs w
        lab := lab + 1
        pure op
      else if k < 62 then do
        let cnt := 60 + (← rand 10)
        let op := IOp.fill h cnt lab
        lab := lab + cnt
        pure op
      else if k < 92 then do
        -- La mitad de las veces, un extremo con mensajes.
        let full := withMsgs s a
        let pickFull := (← rand 2) == 0 && full.size > 0
        let i ← rand (max full.size 1)
        let hr := if pickFull then full.getD i h else h
        let w := (← rand 3) == 0
        pure (IOp.recv hr w)
      else pure (IOp.info h)
    let (s', who, hs) ← emitOp s ncells a op
    s := s'
    pools := pools.modify who (· ++ hs.toArray)

/-- Escenario fijo: un `recv` cuyas capacidades no entran en la CSpace no
cambia nada; en particular, no despierta a quien espera lugar en esa cola.
(Antes, el kernel sacaba el mensaje, despertaba a los emisores y lo
devolvía al frente.) -/
def ipcFullCSpace : GenM Unit := do
  emit "I 2 3"
  let (s, _, x) ← emitOp (initSys 2 3) 2 0 .create
  let (s, _, y) ← emitOp s 2 0 (.give 1 x[1]!)
  let (s, _, z) ← emitOp s 2 0 .create
  -- Un mensaje con una capacidad, y la cola llena detrás.
  let (s, _, _) ← emitOp s 2 0 (.send x[0]! 1 [z[1]!] false)
  let (s, _, _) ← emitOp s 2 0 (.fill x[0]! 63 2)
  -- La cell 0 espera lugar.
  let (s, _, _) ← emitOp s 2 0 (.send x[0]! 65 [] true)
  -- La cell 1 llena su CSpace: el primer mensaje no entra.
  let (s, _, w) ← emitOp s 2 1 .create
  let (s, _, _) ← emitOp s 2 1 (.recv y[0]! false)
  let (s, _, _) ← emitOp s 2 1 (.drop w[1]!)
  let (s, _, _) ← emitOp s 2 1 (.recv y[0]! false)
  let _ ← emitOp s 2 0 (.send x[0]! 65 [] false)

def ipcTraces : GenM Unit := do
  emit "# Generado por `lake exe tracegen` (verification/lean). No editar a mano."
  emit "# I <cells> <límite de cada CSpace>: escenario nuevo, sin canales."
  emit "# <cell> <op> <args> => <resultado> | b=<bloqueadas> q=<colas no vacías> c=<cerrados> n=<capacidades vivas>"
  ipcFullCSpace
  for i in [0:80] do
    ipcTrace (2 + i % 3) ([3, 4, 6, 10, 1024][i % 5]!) (30 + i % 50)

def writeLines (path : String) (gen : GenM Unit) : IO Unit := do
  let (((), _), lines) ← (gen.run ⟨20261119⟩).run #[]
  IO.FS.writeFile path ("\n".intercalate lines.toList ++ "\n")

def main (args : List String) : IO UInt32 := do
  let path := args.headD "/dev/stdout"
  let gen : GenM Unit := do
    emit "# Generado por `lake exe tracegen` (verification/lean). No editar a mano."
    emit "# Formato: <op> <args> => ok <resultado> | err <Error>  len=<capacidades vivas>"
    for i in [0:120] do
      let limit := [2, 3, 5, 8, 16, 1024][i % 6]!
      trace limit (20 + i % 40)
    wrapTrace
  writeLines path gen
  if let some p := args[1]? then writeLines p contractTraces
  if let some p := args[2]? then writeLines p ipcTraces
  return 0
