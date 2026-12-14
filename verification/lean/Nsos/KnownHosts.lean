/-!
# `known_hosts`: la clave de cada servidor SSH

Modelo de lo que hace la consola con la clave de un servidor SSH (punto 18
de `docs/amenazas.md`). Se escribió antes que el código:
`nsos_ssh::known_hosts` (la tabla) y la cell `consola` (`Shell::hostkey`).

La cell `ssh` parsea lo que manda el servidor, así que se la trata como
hostil: no decide nada. Cuando `sunset` le muestra la clave del servidor,
le manda a la consola su SHA-256 (`Check` del contrato `hostkey`, ver
`Contract.hostkey`) y espera `Accept` o `Reject`. La consola tiene la tabla
(una máquina, con su puerto, y la clave que se le guardó) y el almacén donde
se guarda; la cell `ssh` no tiene ninguna capacidad del almacén.

Con cada `Check` la consola mira la tabla:

* la máquina tiene esa misma clave: acepta sin preguntar;
* la máquina tiene **otra** clave: avisa y rechaza, **sin preguntar** (si
  cambió de verdad, la persona la borra con `olvidar` y vuelve a entrar);
* la máquina no está: muestra la huella y pregunta; si la persona dice que
  sí, acepta y la guarda; si no, rechaza y no guarda nada.

La máquina `h` la pone la consola (es la de la sesión que abrió ella, como
se tecleó), nunca la cell. La clave `k` la dice la cell `ssh` y puede ser
cualquiera: los teoremas valen para todo `k`, así que valen aunque la cell
mienta.

## Qué se demuestra

* `known_only_same_key`: si la máquina ya tiene una clave, solo se acepta
  esa, conteste lo que conteste la persona (no hay pregunta que valga).
* `accept_sound`: se acepta solo si la clave es la guardada, o si la
  máquina no tenía ninguna y la persona dijo que sí.
* `accept_then_known`: después de aceptar, la tabla tiene esa clave para
  esa máquina (la próxima vez no se pregunta).
* `check_other`: un `Check` no toca las otras máquinas.
* `entry_origin`: en cualquier secuencia de pedidos (con claves elegidas
  por un adversario) y de `olvidar`, una clave que termina en la tabla
  estaba desde el principio o la persona dijo que sí a **esa** clave para
  **esa** máquina.
* `no_silent_change`: una clave guardada sigue ahí mientras la persona no
  la olvide, haga lo que haga la cell `ssh`.

## Abstracciones

* La tabla es una función de máquinas a claves. Que la del código (un
  arreglo de entradas, `nsos_ssh::known_hosts::Table`) se comporta como esta
  función lo demuestra Kani sobre el código (`lookup_insert`,
  `lookup_insert_other`, `lookup_remove`, `lookup_remove_other`,
  `classify_matches`).
* La clave es su SHA-256: dos claves con el mismo hash son la misma (se
  supone que SHA-256 no tiene colisiones).
* El almacén guarda la tabla entera en cada cambio; que una caída deje la
  tabla vieja o la nueva, nunca una mezcla, es `Store.crash_safe`. Que solo
  la consola pueda escribir el objeto sale de las capacidades
  (`Sys.no_forging`, `Store.change_needs_owner`).
* Una tabla llena no guarda una clave nueva: eso es «no guardar», que estos
  teoremas permiten (la clave se acepta igual esa vez; la próxima se vuelve
  a preguntar).

## Mutaciones que rompen la demostración

Preguntar también cuando la clave cambió (`askOnChange_breaks`: con un
«sí» se acepta y se reemplaza la clave vieja, y `known_only_same_key` y
`no_silent_change` dejan de valer) y guardar la clave aunque la persona diga
que no (`storeOnReject_breaks`: falla `entry_origin`).
-/

namespace Nsos.KnownHosts

/-- Una máquina: el nombre como se tecleó (o la dirección) y el puerto. -/
abbrev Host := Nat

/-- La clave del servidor (su SHA-256 en formato de cable). -/
abbrev Key := Nat

/-- La tabla de la consola: la clave guardada de cada máquina. -/
abbrev Table := Host → Option Key

def empty : Table := fun _ => none

def insert (t : Table) (h : Host) (k : Key) : Table :=
  fun x => if x = h then some k else t x

/-- `olvidar h`. -/
def forget (t : Table) (h : Host) : Table :=
  fun x => if x = h then none else t x

inductive Verdict where
  /-- La máquina tiene esta clave. -/
  | known
  /-- La máquina no está en la tabla. -/
  | unknown
  /-- La máquina tiene otra clave. -/
  | changed
  deriving DecidableEq, Repr

def classify (t : Table) (h : Host) (k : Key) : Verdict :=
  match t h with
  | none => .unknown
  | some k' => if k' = k then .known else .changed

/-- La consola atiende un `Check` por la sesión con `h`: `k` es la clave que
dice la cell `ssh` y `yes` lo que contestaría la persona si se le pregunta.
Devuelve si acepta (`Accept`) y la tabla nueva. -/
def check (t : Table) (h : Host) (k : Key) (yes : Bool) : Bool × Table :=
  match classify t h k with
  | .known => (true, t)
  | .changed => (false, t)
  | .unknown => if yes then (true, insert t h k) else (false, t)

theorem classify_unknown {t : Table} {h : Host} {k : Key}
    (hc : classify t h k = .unknown) : t h = none := by
  unfold classify at hc
  cases hk : t h with
  | none => rfl
  | some k' =>
    rw [hk] at hc
    by_cases e : k' = k <;> simp [e] at hc

/-- Lo que puede hacer un `Check` con la tabla: nada, o guardar la clave de
una máquina que no estaba porque la persona dijo que sí. -/
theorem check_snd (t : Table) (h : Host) (k : Key) (yes : Bool) :
    (check t h k yes).2 = t ∨
      (t h = none ∧ yes = true ∧ (check t h k yes).2 = insert t h k) := by
  unfold check
  cases hc : classify t h k with
  | known => left; rfl
  | changed => left; rfl
  | unknown =>
    cases yes with
    | false => left; rfl
    | true => right; exact ⟨classify_unknown hc, rfl, rfl⟩

theorem known_only_same_key {t : Table} {h : Host} {k k' : Key} {yes : Bool}
    (hk : t h = some k') (ha : (check t h k yes).1 = true) : k = k' := by
  by_cases e : k' = k
  · exact e.symm
  · simp [check, classify, hk, e] at ha

theorem accept_sound {t : Table} {h : Host} {k : Key} {yes : Bool}
    (ha : (check t h k yes).1 = true) :
    t h = some k ∨ (t h = none ∧ yes = true) := by
  cases hk : t h with
  | none =>
    cases yes with
    | false => simp [check, classify, hk] at ha
    | true => simp
  | some k' =>
    have := known_only_same_key hk ha
    subst this
    simp

theorem accept_then_known {t : Table} {h : Host} {k : Key} {yes : Bool}
    (ha : (check t h k yes).1 = true) : (check t h k yes).2 h = some k := by
  rcases accept_sound ha with hk | ⟨hn, hy⟩
  · have hc : classify t h k = .known := by simp [classify, hk]
    simp [check, hc, hk]
  · subst hy
    have hc : classify t h k = .unknown := by simp [classify, hn]
    simp [check, hc, insert]

theorem check_other {t : Table} {h h' : Host} {k : Key} {yes : Bool}
    (hne : h' ≠ h) : (check t h k yes).2 h' = t h' := by
  rcases check_snd t h k yes with e | ⟨_, _, e⟩
  · rw [e]
  · rw [e]; simp [insert, hne]

/-! ## Secuencias de pedidos -/

inductive Event where
  /-- La cell `ssh` de una sesión con `h` pide `Check` con la clave `k`
  (la que quiera); la persona contestaría `yes`. -/
  | check (h : Host) (k : Key) (yes : Bool)
  /-- La persona escribe `olvidar h`. -/
  | forget (h : Host)
  deriving DecidableEq, Repr

def step (t : Table) : Event → Table
  | .check h k yes => (check t h k yes).2
  | .forget h => forget t h

def run (t : Table) (es : List Event) : Table := es.foldl step t

theorem step_origin {t : Table} {e : Event} {h : Host} {k : Key}
    (hs : step t e h = some k) : t h = some k ∨ e = .check h k true := by
  cases e with
  | check h' k' yes =>
    simp only [step] at hs
    rcases check_snd t h' k' yes with e | ⟨_, hy, e⟩
    · rw [e] at hs; exact Or.inl hs
    · rw [e] at hs
      by_cases hh : h = h'
      · subst hh
        simp [insert] at hs
        subst hs; subst hy
        exact Or.inr rfl
      · simp [insert, hh] at hs
        exact Or.inl hs
  | forget h' =>
    simp only [step, forget] at hs
    by_cases hh : h = h'
    · simp [hh] at hs
    · simp [hh] at hs
      exact Or.inl hs

theorem entry_origin (t : Table) (es : List Event) {h : Host} {k : Key}
    (hr : run t es h = some k) : t h = some k ∨ Event.check h k true ∈ es := by
  induction es generalizing t with
  | nil => exact Or.inl hr
  | cons e es ih =>
    simp only [run, List.foldl_cons] at hr
    rcases ih (step t e) hr with hs | hm
    · rcases step_origin hs with ht | he
      · exact Or.inl ht
      · subst he; exact Or.inr (List.mem_cons.mpr (Or.inl rfl))
    · exact Or.inr (List.mem_cons.mpr (Or.inr hm))

theorem step_keeps {t : Table} {e : Event} {h : Host} {k : Key}
    (hk : t h = some k) (hf : e ≠ .forget h) : step t e h = some k := by
  cases e with
  | check h' k' yes =>
    simp only [step]
    rcases check_snd t h' k' yes with e | ⟨hn, _, e⟩
    · rw [e]; exact hk
    · rw [e]
      by_cases hh : h = h'
      · subst hh; rw [hk] at hn; cases hn
      · simp [insert, hh, hk]
  | forget h' =>
    have hh : h ≠ h' := fun hh => hf (by rw [hh])
    simp [step, forget, hh, hk]

theorem no_silent_change (t : Table) (es : List Event) {h : Host} {k : Key}
    (hk : t h = some k) (hf : ∀ e ∈ es, e ≠ .forget h) : run t es h = some k := by
  induction es generalizing t with
  | nil => exact hk
  | cons e es ih =>
    simp only [run, List.foldl_cons]
    exact ih (step t e) (step_keeps hk (hf e (List.mem_cons.mpr (Or.inl rfl))))
      (fun e' he' => hf e' (List.mem_cons.mpr (Or.inr he')))

/-! ## Mutaciones -/

/-- Mutación: preguntar también cuando la clave cambió (y reemplazarla si la
persona dice que sí). -/
def checkAskOnChange (t : Table) (h : Host) (k : Key) (yes : Bool) : Bool × Table :=
  match classify t h k with
  | .known => (true, t)
  | .changed => if yes then (true, insert t h k) else (false, t)
  | .unknown => if yes then (true, insert t h k) else (false, t)

/-- Con la máquina 0 guardada con la clave 1, alguien en el medio presenta la
clave 2: la mutación la acepta (falla `known_only_same_key`) y la guarda en
lugar de la vieja (falla `no_silent_change`). -/
theorem askOnChange_breaks :
    (checkAskOnChange (insert empty 0 1) 0 2 true).1 = true ∧
      (checkAskOnChange (insert empty 0 1) 0 2 true).2 0 = some 2 := by
  decide

/-- Mutación: guardar la clave aunque la persona diga que no. -/
def checkStoreOnReject (t : Table) (h : Host) (k : Key) (yes : Bool) : Bool × Table :=
  match classify t h k with
  | .known => (true, t)
  | .changed => (false, t)
  | .unknown => if yes then (true, insert t h k) else (false, insert t h k)

/-- La persona dice que no a la clave 5 de la máquina 0 y la mutación la
guarda igual: la tabla tiene una clave que nadie aceptó (falla
`entry_origin`), y la próxima vez se acepta sin preguntar. -/
theorem storeOnReject_breaks :
    (checkStoreOnReject empty 0 5 false).1 = false ∧
      (checkStoreOnReject empty 0 5 false).2 0 = some 5 ∧
      (check (checkStoreOnReject empty 0 5 false).2 0 5 false).1 = true := by
  decide

end Nsos.KnownHosts
