import Nsos.Memory

/-!
# DMA de los dispositivos a través del IOMMU

Modelo del punto 2 de `docs/amenazas.md` («DMA sin IOMMU»). Se escribe
antes que el código del kernel (`kernel/src/arch/x86_64/iommu.rs`).

Sin IOMMU, un dispositivo lee y escribe cualquier marco de la RAM: el driver
que lo maneja (una cell) es de confianza respecto a la memoria. Con el
IOMMU, cada dispositivo tiene un **dominio**: los objetos `Memory` que el
kernel le asignó. El dispositivo solo llega a los marcos de esos objetos;
cualquier otro acceso lo bloquea el IOMMU.

## Pasos del modelo y su código

| Paso | Código |
|---|---|
| `alloc a fs` | marcos propios de una cell (`cell::spawn`) |
| `memCreate fs` | `mem_create`: un objeto que no es para DMA |
| `dmaCreate d fs` | el kernel crea un objeto de DMA para el dispositivo `d` (`MemObj::new` al entregarle recursos a un driver) |
| `attach d o` | `iommu::attach`: mapea el objeto en el dominio de `d` |
| `detach d o` | `iommu::detach`: lo quita del dominio y vacía la IOTLB de `d` |
| `freeObj o` | se libera el objeto (`Drop for MemObj`) |
| `freeCell a` | se liberan los marcos propios de una cell |
| `dma d f` | el dispositivo `d` accede al marco `f`; la traducción queda en la IOTLB |

La IOTLB (`cache`) se modela aparte del dominio: es lo que el dispositivo
todavía puede alcanzar aunque el kernel ya haya cambiado las tablas.

## Qué se demuestra

* `step_inv`: el invariante se mantiene en todo paso. Todo objeto del
  dominio de `d` se creó para `d`; todo marco que la IOTLB de `d` alcanza
  es de un objeto del dominio de `d`.
* `dma_only_own`: un acceso de DMA del dispositivo `d` que el IOMMU deja
  pasar toca un marco de un objeto creado para `d`. Por lo tanto nunca
  toca un marco del kernel (`dma_not_kernel`), uno libre o ya liberado
  (`dma_not_free`: sin uso después de liberar), uno propio de una cell
  (`dma_not_cell`), uno de un objeto de `mem_create` (`dma_not_memcreate`)
  ni uno de un objeto de otro dispositivo (`dma_not_other`).
* `run_dma_only_own`: lo mismo en toda ejecución desde el arranque.

## Abstracciones

* Los marcos de un objeto se dan de una vez; el dominio mapea el objeto
  entero (en el kernel, página por página con la dirección física como
  dirección de DMA).
* Que las tablas del IOMMU hagan lo que dice el dominio se prueba en QEMU
  (`ktest`, dispositivo `edu`): no hay un modelo del formato de las tablas.
* Los dispositivos no se modelan por dentro: cualquier `dma d f` puede
  pedirse en cualquier momento, como haría un driver malicioso.

## Mutaciones que rompen la demostración

Cada una hace fallar `step_inv` (y con él `dma_only_own`): que `attach`
acepte un objeto que no se creó para ese dispositivo, liberar un objeto que
sigue en un dominio, quitar un objeto del dominio sin vaciar la IOTLB, y que
el IOMMU deje pasar el acceso a cualquier objeto (no solo a los del dominio).
-/

namespace Nsos.IommuModel

open Nsos.Mem (Owner)

structure St where
  owner : Nat → Owner
  /-- Para qué dispositivo creó el kernel cada objeto (`none`: no es de DMA). -/
  dmaFor : Nat → Option Nat
  /-- Dominio de cada dispositivo: qué objetos tiene mapeados. -/
  dom : Nat → Nat → Bool
  /-- El objeto está en algún dominio (en el kernel, el dominio guarda una
  referencia al objeto: no se libera mientras esté mapeado). -/
  inDom : Nat → Bool
  /-- IOTLB de cada dispositivo: a qué marcos tiene una traducción guardada. -/
  cache : Nat → Nat → Bool
  /-- Próximo identificador de objeto. -/
  next : Nat

inductive Ev where
  | alloc (a : Nat) (fs : List Nat)
  | memCreate (fs : List Nat)
  | dmaCreate (d : Nat) (fs : List Nat)
  | attach (d o : Nat)
  | detach (d o : Nat)
  | freeObj (o : Nat)
  | freeCell (a : Nat)
  | dma (d f : Nat)

/-- ¿Son libres todos los marcos de `fs`? -/
def St.allFree (s : St) (fs : List Nat) : Bool := fs.all fun f => s.owner f == .free

/-- Los marcos de `fs` pasan a `w`. -/
def St.give (s : St) (fs : List Nat) (w : Owner) : Nat → Owner :=
  fun f => if f ∈ fs then w else s.owner f

/-- ¿Deja pasar el IOMMU un acceso de `d` a `f` según las tablas? -/
def St.mapped (s : St) (d f : Nat) : Bool :=
  match s.owner f with
  | .obj o => s.dom d o
  | _ => false

def St.step (s : St) : Ev → Option St
  | .alloc a fs => if s.allFree fs then some { s with owner := s.give fs (.cell a) } else none
  | .memCreate fs =>
    if s.allFree fs then some { s with owner := s.give fs (.obj s.next), next := s.next + 1 }
    else none
  | .dmaCreate d fs =>
    if s.allFree fs then
      some { s with
        owner := s.give fs (.obj s.next)
        dmaFor := fun o => if o = s.next then some d else s.dmaFor o
        next := s.next + 1 }
    else none
  | .attach d o =>
    if s.dmaFor o = some d then
      some { s with
        dom := fun d' o' => if d' = d ∧ o' = o then true else s.dom d' o'
        inDom := fun o' => if o' = o then true else s.inDom o' }
    else none
  | .detach d o =>
    if s.dmaFor o = some d then
      some { s with
        dom := fun d' o' => if d' = d ∧ o' = o then false else s.dom d' o'
        inDom := fun o' => if o' = o then false else s.inDom o'
        cache := fun d' f => if d' = d then false else s.cache d' f }
    else none
  | .freeObj o =>
    if s.inDom o = false then
      some { s with owner := fun f => if s.owner f = .obj o then .free else s.owner f }
    else none
  | .freeCell a => some { s with owner := fun f => if s.owner f = .cell a then .free else s.owner f }
  | .dma d f =>
    if s.cache d f ∨ s.mapped d f then
      some { s with cache := fun d' f' => if d' = d ∧ f' = f then true else s.cache d' f' }
    else none

/-- Invariante. -/
structure St.Inv (s : St) : Prop where
  /-- Todo objeto del dominio de `d` se creó para `d`. -/
  dom_dma : ∀ d o, s.dom d o = true → s.dmaFor o = some d
  /-- Lo que alcanza la IOTLB de `d` es de un objeto de su dominio. -/
  cache_dom : ∀ d f, s.cache d f = true → ∃ o, s.owner f = .obj o ∧ s.dom d o = true
  /-- Lo que está en un dominio está marcado (y no se libera). -/
  dom_in : ∀ d o, s.dom d o = true → s.inDom o = true
  /-- Los identificadores que todavía no se dieron no son de DMA. -/
  fresh : ∀ o, s.next ≤ o → s.dmaFor o = none

theorem allFree_of {s : St} {fs : List Nat} (h : s.allFree fs = true) {f : Nat} (hf : f ∈ fs) :
    s.owner f = .free := by
  simp only [St.allFree, List.all_eq_true, beq_iff_eq] at h
  exact h f hf

/-- Un marco que alcanza la IOTLB no es libre, así que no lo toma ningún
paso que reparte marcos libres. -/
theorem cache_not_in {s : St} (h : s.Inv) {fs : List Nat} (hfree : s.allFree fs = true)
    {d f : Nat} (hc : s.cache d f = true) : f ∉ fs := by
  intro hf
  obtain ⟨o, ho, _⟩ := h.cache_dom d f hc
  rw [allFree_of hfree hf] at ho
  cases ho

theorem step_inv {s s' : St} {e : Ev} (h : s.Inv) (hs : s.step e = some s') : s'.Inv := by
  cases e with
  | alloc a fs =>
    simp only [St.step] at hs
    split at hs
    · rename_i hfree
      cases hs
      refine ⟨h.dom_dma, fun d f hc => ?_, h.dom_in, h.fresh⟩
      obtain ⟨o, ho, hd⟩ := h.cache_dom d f hc
      exact ⟨o, by simp [St.give, cache_not_in h hfree hc, ho], hd⟩
    · cases hs
  | memCreate fs =>
    simp only [St.step] at hs
    split at hs
    · rename_i hfree
      cases hs
      refine ⟨h.dom_dma, fun d f hc => ?_, h.dom_in, fun o ho => h.fresh o (by simp at ho; omega)⟩
      obtain ⟨o, ho, hd⟩ := h.cache_dom d f hc
      exact ⟨o, by simp [St.give, cache_not_in h hfree hc, ho], hd⟩
    · cases hs
  | dmaCreate d fs =>
    simp only [St.step] at hs
    split at hs
    · rename_i hfree
      cases hs
      refine ⟨fun d' o hd => ?_, fun d' f hc => ?_, h.dom_in, fun o ho => ?_⟩
      · have := h.dom_dma d' o hd
        have hne : o ≠ s.next := by
          intro he; subst he; rw [h.fresh _ (Nat.le_refl _)] at this; cases this
        simp [hne, this]
      · obtain ⟨o, ho, hd⟩ := h.cache_dom d' f hc
        exact ⟨o, by simp [St.give, cache_not_in h hfree hc, ho], hd⟩
      · simp only at ho
        have hne : o ≠ s.next := by omega
        simp only [hne, ite_false]
        exact h.fresh o (by omega)
    · cases hs
  | attach d o =>
    simp only [St.step] at hs
    split at hs
    · rename_i hd
      cases hs
      refine ⟨fun d' o' hdo => ?_, fun d' f hc => ?_, fun d' o' hdo => ?_, h.fresh⟩
      · by_cases hx : d' = d ∧ o' = o
        · obtain ⟨rfl, rfl⟩ := hx; exact hd
        · simp only [hx, ite_false] at hdo; exact h.dom_dma d' o' hdo
      · obtain ⟨o', ho, hdo⟩ := h.cache_dom d' f hc
        refine ⟨o', ho, ?_⟩
        by_cases hx : d' = d ∧ o' = o
        · simp [hx]
        · simp only [hx, ite_false]; exact hdo
      · by_cases hx : o' = o
        · simp [hx]
        · have : ¬(d' = d ∧ o' = o) := fun h' => hx h'.2
          simp only [this, ite_false] at hdo
          simp only [hx, ite_false]; exact h.dom_in d' o' hdo
    · cases hs
  | detach d o =>
    simp only [St.step] at hs
    split at hs
    · rename_i hdo0
      cases hs
      refine ⟨fun d' o' hdo => ?_, fun d' f hc => ?_, fun d' o' hdo => ?_, h.fresh⟩
      · by_cases hx : d' = d ∧ o' = o
        · simp [hx] at hdo
        · simp only [hx, ite_false] at hdo; exact h.dom_dma d' o' hdo
      · by_cases hd : d' = d
        · simp [hd] at hc
        · simp only [hd, ite_false] at hc
          obtain ⟨o', ho, hdo⟩ := h.cache_dom d' f hc
          refine ⟨o', ho, ?_⟩
          have : ¬(d' = d ∧ o' = o) := fun h' => hd h'.1
          simp only [this, ite_false]; exact hdo
      · by_cases hx : d' = d ∧ o' = o
        · simp [hx] at hdo
        · simp only [hx, ite_false] at hdo
          by_cases ho : o' = o
          · -- Otro dispositivo con el mismo objeto: imposible, el objeto es de `d`.
            subst ho
            have h1 := h.dom_dma d' o' hdo
            rw [hdo0] at h1
            cases h1
            exact absurd ⟨rfl, rfl⟩ hx
          · simp only [ho, ite_false]; exact h.dom_in d' o' hdo
    · cases hs
  | freeObj o =>
    simp only [St.step] at hs
    split at hs
    · rename_i hnot
      cases hs
      refine ⟨h.dom_dma, fun d f hc => ?_, h.dom_in, h.fresh⟩
      obtain ⟨o', ho, hdo⟩ := h.cache_dom d f hc
      have hne : o' ≠ o := by
        intro he; subst he; rw [h.dom_in d o' hdo] at hnot; cases hnot
      refine ⟨o', ?_, hdo⟩
      simp [ho, hne]
    · cases hs
  | freeCell a =>
    simp only [St.step] at hs
    cases hs
    refine ⟨h.dom_dma, fun d f hc => ?_, h.dom_in, h.fresh⟩
    obtain ⟨o, ho, hdo⟩ := h.cache_dom d f hc
    exact ⟨o, by simp [ho], hdo⟩
  | dma d f =>
    simp only [St.step] at hs
    split at hs
    · rename_i hok
      cases hs
      refine ⟨h.dom_dma, fun d' f' hc => ?_, h.dom_in, h.fresh⟩
      by_cases hx : d' = d ∧ f' = f
      · obtain ⟨rfl, rfl⟩ := hx
        rcases hok with hc' | hm
        · exact h.cache_dom d' f' hc'
        · simp only [St.mapped] at hm
          split at hm
          · rename_i o ho; exact ⟨o, ho, hm⟩
          all_goals cases hm
      · simp only [hx, ite_false] at hc
        exact h.cache_dom d' f' hc
    · cases hs

/-- **Un dispositivo solo llega a lo suyo**: si el IOMMU deja pasar un acceso
de `d` al marco `f`, ese marco es de un objeto que el kernel creó para `d`. -/
theorem dma_only_own {s s' : St} {d f : Nat} (h : s.Inv) (hs : s.step (.dma d f) = some s') :
    ∃ o, s.owner f = .obj o ∧ s.dmaFor o = some d := by
  have h' := step_inv h hs
  have hc : s'.cache d f = true := by
    simp only [St.step] at hs
    split at hs
    · cases hs; simp
    · cases hs
  have hown : s'.owner f = s.owner f := by
    simp only [St.step] at hs
    split at hs
    · cases hs; rfl
    · cases hs
  have hdom : s'.dmaFor = s.dmaFor := by
    simp only [St.step] at hs
    split at hs
    · cases hs; rfl
    · cases hs
  obtain ⟨o, ho, hd⟩ := h'.cache_dom d f hc
  exact ⟨o, hown ▸ ho, hdom ▸ h'.dom_dma d o hd⟩

theorem dma_not_kernel {s s' : St} {d f : Nat} (h : s.Inv) (hs : s.step (.dma d f) = some s') :
    s.owner f ≠ .kernel := by
  obtain ⟨o, ho, _⟩ := dma_only_own h hs; rw [ho]; intro he; cases he

/-- Sin uso después de liberar: un marco libre (también uno que se liberó
mientras el dispositivo lo tenía en su IOTLB) nunca se alcanza. -/
theorem dma_not_free {s s' : St} {d f : Nat} (h : s.Inv) (hs : s.step (.dma d f) = some s') :
    s.owner f ≠ .free := by
  obtain ⟨o, ho, _⟩ := dma_only_own h hs; rw [ho]; intro he; cases he

theorem dma_not_cell {s s' : St} {d f a : Nat} (h : s.Inv) (hs : s.step (.dma d f) = some s') :
    s.owner f ≠ .cell a := by
  obtain ⟨o, ho, _⟩ := dma_only_own h hs; rw [ho]; intro he; cases he

/-- Un objeto de `mem_create` (o uno que el kernel no creó para DMA) nunca
se alcanza. -/
theorem dma_not_memcreate {s s' : St} {d f o : Nat} (h : s.Inv)
    (hs : s.step (.dma d f) = some s') (ho : s.owner f = .obj o) (hn : s.dmaFor o = none) :
    False := by
  obtain ⟨o', ho', hd⟩ := dma_only_own h hs
  rw [ho] at ho'; cases ho'; rw [hn] at hd; cases hd

/-- Un dispositivo no alcanza los objetos de otro. -/
theorem dma_not_other {s s' : St} {d d' f o : Nat} (h : s.Inv)
    (hs : s.step (.dma d f) = some s') (ho : s.owner f = .obj o) (hd' : s.dmaFor o = some d') :
    d' = d := by
  obtain ⟨o', ho', hd⟩ := dma_only_own h hs
  rw [ho] at ho'; cases ho'; rw [hd'] at hd; cases hd; rfl

/-- Ejecuciones. -/
inductive Run : St → List Ev → St → Prop
  | nil (s : St) : Run s [] s
  | cons {s s' s'' : St} {e : Ev} {es : List Ev} :
      s.step e = some s' → Run s' es s'' → Run s (e :: es) s''

/-- Al arrancar no hay objetos, dominios vacíos y las IOTLB vacías (el
kernel las invalida antes de prender la traducción). -/
def init (owner : Nat → Owner) : St :=
  ⟨owner, fun _ => none, fun _ _ => false, fun _ => false, fun _ _ => false, 0⟩

theorem inv_init (owner : Nat → Owner) : (init owner).Inv :=
  ⟨fun _ _ h => (by cases h), fun _ _ h => (by cases h), fun _ _ h => (by cases h),
    fun _ _ => rfl⟩

theorem run_inv {s s' : St} {es : List Ev} (hr : Run s es s') (h : s.Inv) : s'.Inv := by
  induction hr with
  | nil => exact h
  | cons hs _ ih => exact ih (step_inv h hs)

/-- En toda ejecución desde el arranque, un dispositivo solo llega a los
objetos que el kernel creó para él. -/
theorem run_dma_only_own {owner : Nat → Owner} {s s' : St} {es : List Ev} {d f : Nat}
    (hr : Run (init owner) es s) (hs : s.step (.dma d f) = some s') :
    ∃ o, s.owner f = .obj o ∧ s.dmaFor o = some d :=
  dma_only_own (run_inv hr (inv_init owner)) hs

end Nsos.IommuModel
