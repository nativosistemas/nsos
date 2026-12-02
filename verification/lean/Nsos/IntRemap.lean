/-!
# Remapeo de interrupciones (VT-d)

Modelo de la parte de interrupciones del IOMMU, siguiente paso del punto 2
de `docs/amenazas.md`. Se escribe antes que el código
(`kernel/src/arch/x86_64/iommu.rs`, `ioapic.rs`).

En x86_64, una interrupción de un dispositivo es una escritura en el rango
`0xFEE00000`: el IOMMU no la traduce como DMA, la entrega como
interrupción. Sin remapeo, cualquier dispositivo que haga DMA puede escribir
ahí el vector que quiera: una excepción (el kernel entra en pánico), el de
las syscalls o el de la línea de otro driver.

Con remapeo, hay dos formatos de mensaje:

* **Compatible** (el vector va en el mensaje): el kernel lo bloquea entero
  (`GCMD.CFI` apagado).
* **Remapeable** (el mensaje trae un índice): el IOMMU busca la entrada en
  la tabla de remapeo (IRTE). La entrada dice el vector y de qué origen
  (bus, dispositivo y función) acepta el mensaje (`SVT`): uno de otro origen
  se bloquea.

El kernel solo escribe entradas para las líneas del IOAPIC, con el IOAPIC
como único origen y vectores del rango de las líneas.

## Qué se demuestra

* `step_inv`: el invariante se mantiene en todo paso del kernel.
* `only_ioapic`: toda interrupción que se entrega viene del IOAPIC y tiene
  el vector de una entrada que escribió el kernel.
* `device_silent`: un dispositivo que no es el IOAPIC no dispara ninguna
  interrupción, con ningún mensaje.
* `vector_in_range`: lo que se entrega es un vector de las líneas: nunca una
  excepción (0 a 31) ni el de las syscalls.
* `run_only_ioapic`: lo mismo en toda ejecución desde que se prende.

## Abstracciones

* La caché de entradas del IOMMU (IEC) no se modela: toda entrada que el
  kernel escribió alguna vez tiene al IOAPIC de origen y un vector del
  rango, así que una entrada vieja en la caché cumple lo mismo. El kernel
  la invalida igual al cambiar la tabla.
* El formato de los mensajes y de las entradas lo prueban Kani
  (`nsos_kcore::vtd`) y QEMU (`edu` intentando inyectar interrupciones).

## Mutaciones que rompen la demostración

Aceptar el formato compatible (`CFI` prendido), no comprobar el origen en
los mensajes remapeables, que el kernel escriba una entrada con otro
origen, y que la escriba con un vector fuera del rango de las líneas.
-/

namespace Nsos.IntRemapModel

/-- Primer vector de las líneas del IOAPIC y cuántas hay
(`ioapic::VECTOR_BASE`, 24 pines). -/
def vecBase : Nat := 48
def vecCount : Nat := 24

/-- Entrada de la tabla de remapeo. -/
structure Irte where
  vector : Nat
  /-- Origen aceptado (bus, dispositivo y función, como un número). -/
  sid : Nat

structure St where
  /-- ¿Se aceptan mensajes en formato compatible? -/
  cfi : Bool
  irte : Nat → Option Irte

/-- Mensaje de interrupción que escribe un dispositivo. -/
inductive Msg where
  | compat (vector : Nat)
  | remap (index : Nat)

/-- Lo que hace el IOMMU con un mensaje del origen `src`: el vector que
entrega, o `none` si lo bloquea. -/
def St.deliver (s : St) (src : Nat) : Msg → Option Nat
  | .compat v => if s.cfi then some v else none
  | .remap i =>
    match s.irte i with
    | some e => if e.sid = src then some e.vector else none
    | none => none

/-- Pasos del kernel sobre la tabla. -/
inductive Ev where
  /-- Programar la línea `pin` del IOAPIC (`ioapic::init`, `route`). -/
  | set (i pin : Nat)
  /-- Quitar una entrada. -/
  | clear (i : Nat)

def St.step (ioapic : Nat) (s : St) : Ev → Option St
  | .set i pin =>
    if pin < vecCount then
      some { s with irte := fun j => if j = i then some ⟨vecBase + pin, ioapic⟩ else s.irte j }
    else none
  | .clear i => some { s with irte := fun j => if j = i then none else s.irte j }

/-- Invariante: formato compatible bloqueado, y toda entrada es del IOAPIC
con un vector de las líneas. -/
structure St.Inv (ioapic : Nat) (s : St) : Prop where
  no_compat : s.cfi = false
  sid : ∀ i e, s.irte i = some e → e.sid = ioapic
  vec : ∀ i e, s.irte i = some e → vecBase ≤ e.vector ∧ e.vector < vecBase + vecCount

theorem step_inv {ioapic : Nat} {s s' : St} {e : Ev} (h : s.Inv ioapic)
    (hs : s.step ioapic e = some s') : s'.Inv ioapic := by
  cases e with
  | set i pin =>
    simp only [St.step] at hs
    split at hs
    · rename_i hp
      cases hs
      refine ⟨h.no_compat, fun j e he => ?_, fun j e he => ?_⟩
      · by_cases hj : j = i
        · simp only [hj, ite_true] at he; cases he; rfl
        · simp only [hj, ite_false] at he; exact h.sid j e he
      · by_cases hj : j = i
        · simp only [hj, ite_true] at he; cases he; simp only; omega
        · simp only [hj, ite_false] at he; exact h.vec j e he
    · cases hs
  | clear i =>
    simp only [St.step] at hs
    cases hs
    refine ⟨h.no_compat, fun j e he => ?_, fun j e he => ?_⟩
    · by_cases hj : j = i
      · simp [hj] at he
      · simp only [hj, ite_false] at he; exact h.sid j e he
    · by_cases hj : j = i
      · simp [hj] at he
      · simp only [hj, ite_false] at he; exact h.vec j e he

/-- **Solo el IOAPIC dispara interrupciones**, y con el vector de una
entrada que escribió el kernel. -/
theorem only_ioapic {ioapic src v : Nat} {s : St} {m : Msg} (h : s.Inv ioapic)
    (hd : s.deliver src m = some v) :
    src = ioapic ∧ ∃ i, s.irte i = some ⟨v, ioapic⟩ := by
  cases m with
  | compat w => simp [St.deliver, h.no_compat] at hd
  | remap i =>
    simp only [St.deliver] at hd
    split at hd
    · rename_i e he
      split at hd
      · rename_i hsid
        cases hd
        have := h.sid i e he
        refine ⟨by rw [← hsid, this], i, ?_⟩
        rw [he]; cases e; simp_all
      · cases hd
    · cases hd

/-- Un dispositivo que no es el IOAPIC no dispara ninguna interrupción. -/
theorem device_silent {ioapic src : Nat} {s : St} (h : s.Inv ioapic) (hne : src ≠ ioapic)
    (m : Msg) : s.deliver src m = none := by
  cases hd : s.deliver src m with
  | none => rfl
  | some v => exact absurd (only_ioapic h hd).1 hne

/-- Lo que se entrega es un vector de las líneas: nunca una excepción ni el
de las syscalls (`0x80`). -/
theorem vector_in_range {ioapic src v : Nat} {s : St} {m : Msg} (h : s.Inv ioapic)
    (hd : s.deliver src m = some v) : 32 ≤ v ∧ v ≠ 0x80 := by
  obtain ⟨_, i, hi⟩ := only_ioapic h hd
  have := h.vec i _ hi
  simp only [vecBase, vecCount] at this
  omega

/-- Ejecuciones. -/
inductive Run (ioapic : Nat) : St → List Ev → St → Prop
  | nil (s : St) : Run ioapic s [] s
  | cons {s s' s'' : St} {e : Ev} {es : List Ev} :
      s.step ioapic e = some s' → Run ioapic s' es s'' → Run ioapic s (e :: es) s''

/-- Al prender el remapeo: tabla vacía y formato compatible bloqueado. -/
def init : St := ⟨false, fun _ => none⟩

theorem inv_init (ioapic : Nat) : init.Inv ioapic :=
  ⟨rfl, fun _ _ h => (by cases h), fun _ _ h => (by cases h)⟩

theorem run_inv {ioapic : Nat} {s s' : St} {es : List Ev} (hr : Run ioapic s es s')
    (h : s.Inv ioapic) : s'.Inv ioapic := by
  induction hr with
  | nil => exact h
  | cons hs _ ih => exact ih (step_inv h hs)

/-- En toda ejecución desde que se prende el remapeo, ningún dispositivo que
no sea el IOAPIC dispara una interrupción. -/
theorem run_only_ioapic {ioapic src : Nat} {s : St} {es : List Ev}
    (hr : Run ioapic init es s) (hne : src ≠ ioapic) (m : Msg) : s.deliver src m = none :=
  device_silent (run_inv hr (inv_init ioapic)) hne m

end Nsos.IntRemapModel
