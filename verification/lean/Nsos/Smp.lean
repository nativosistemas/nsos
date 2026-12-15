/-!
# SMP: el lock grande del kernel y las pilas de los hilos

Modelo del protocolo con que varios núcleos comparten el kernel. Se escribe
antes que el código (`kernel/src/smp.rs`, `kernel/src/sched.rs` y las rutas
de interrupción de cada arquitectura).

Cada hilo tiene su pila de kernel, y un cambio de contexto es pasar de una
pila a otra (`arch::idt`, `arch::trap`). El peligro con varios núcleos es
que dos usen la misma pila a la vez: un núcleo deja un hilo en la cola de
listos y, mientras todavía corre sobre su pila (la ruta de interrupción
termina de volver), otro núcleo lo toma y lo reanuda en esa misma pila.

El kernel tiene un **lock grande** (el `owner` del modelo): solo el núcleo
que lo tiene ejecuta código del kernel fuera de las rutas de entrada y
salida, y solo él elige hilos. Las reglas:

* Al entrar desde una cell (`trap`), el núcleo pasa a la pila de su hilo
  actual (el stub copia ahí el marco) **antes** de tomar el lock (`lock`).
* Elegir otro hilo (`pick`) exige el lock y estar sobre la pila del actual;
  el núcleo sigue sobre la pila vieja hasta que la ruta de salida cambia de
  pila (`jump`).
* El lock se suelta (`release`) solo sobre la pila del hilo actual: al volver
  a una cell, **después** del cambio de pila; al volver a un hilo del kernel
  si otro núcleo lo espera (y se vuelve a pedir, `lock`); en el hilo *idle*
  antes de `hlt`/`wfi`; o en un hilo (del kernel o en una syscall)
  durante trabajo lento que solo toca datos con lock propio
  (`smp::unlocked`), también al volver a ese hilo después de una
  interrupción que lo tomó en el medio.

## Qué se demuestra

* `stacks_exclusive`: dos núcleos nunca están sobre la pila del mismo hilo.
* `ready_free`: un hilo de la cola de listos no está en uso por ningún
  núcleo salvo, a lo sumo, el que tiene el lock (y que todavía no cambió de
  pila).

## Abstracciones

* Núcleos e hilos son números; `cur c` es el hilo actual del núcleo `c`
  (el *idle* también es un hilo), `on c` la pila en la que está (`none`:
  corre una cell, en su pila de usuario, o está en la de entrada).
* No se modela qué hace el kernel con el lock: con él, el kernel es
  monoprocesador (las invariantes de un solo núcleo siguen valiendo).
* Un hilo que termina o se bloquea simplemente no vuelve a la cola (`back`).

## Mutaciones que rompen la demostración

Soltar el lock antes de cambiar de pila (sacar la condición de `release`
sobre `on c`) hace fallar `inv_step`: el núcleo queda sobre la pila de un
hilo listo sin el lock, y otro núcleo puede tomarlo. También falla sacar
de `pick` que el núcleo tenga el lock.
-/

namespace Nsos.SmpModel

/-- Actualizar una función en un punto. -/
def upd {α : Type} (f : Nat → α) (k : Nat) (v : α) : Nat → α :=
  fun x => if x = k then v else f x

theorem upd_eq {α : Type} (f : Nat → α) (k : Nat) (v : α) : upd f k v k = v := by
  simp [upd]

theorem upd_ne {α : Type} (f : Nat → α) {k x : Nat} (v : α) (h : x ≠ k) :
    upd f k v x = f x := by
  simp [upd, h]

structure St where
  /-- Quién tiene el lock grande. -/
  owner : Option Nat
  /-- Hilo actual de cada núcleo. -/
  cur : Nat → Nat
  /-- Pila de kernel en la que está cada núcleo. -/
  on : Nat → Option Nat
  /-- Cola de listos. -/
  ready : Nat → Bool

inductive Step : St → St → Prop where
  /-- Entrada desde una cell: el stub pasa a la pila del hilo actual. -/
  | trap (s : St) (c : Nat) :
      s.on c = none → Step s { s with on := upd s.on c (some (s.cur c)) }
  /-- Tomar el lock grande. -/
  | lock (s : St) (c : Nat) :
      s.owner = none → Step s { s with owner := some c }
  /-- El scheduler elige `t`; el actual vuelve a la cola si `back`. -/
  | pick (s : St) (c t : Nat) (back : Bool) :
      s.owner = some c → s.on c = some (s.cur c) → s.ready t = true →
      Step s { s with cur := upd s.cur c t,
                      ready := upd (upd s.ready (s.cur c) back) t false }
  /-- La ruta de salida pasa a la pila del hilo elegido. -/
  | jump (s : St) (c : Nat) :
      s.owner = some c → Step s { s with on := upd s.on c (some (s.cur c)) }
  /-- Soltar el lock, solo sobre la pila del hilo actual. -/
  | release (s : St) (c : Nat) :
      s.owner = some c → (∀ t, s.on c = some t → t = s.cur c) →
      Step s { s with owner := none }
  /-- Volver a la cell del hilo actual. -/
  | iret (s : St) (c : Nat) :
      s.on c = some (s.cur c) → Step s { s with on := upd s.on c none }
  /-- Despertar (o crear) un hilo que no es el actual de ningún núcleo. -/
  | wake (s : St) (t : Nat) :
      (∀ c, s.cur c ≠ t) → Step s { s with ready := upd s.ready t true }

def init : St :=
  { owner := none, cur := fun c => c, on := fun _ => none, ready := fun _ => false }

inductive Reachable : St → Prop where
  | init : Reachable init
  | step {s t : St} : Reachable s → Step s t → Reachable t

/-- Los hilos actuales son distintos y no están en la cola; un núcleo que
está sobre la pila de otro hilo que el actual tiene el lock, y ese hilo no
es el actual de nadie. -/
def Inv (s : St) : Prop :=
  (∀ c₁ c₂, c₁ ≠ c₂ → s.cur c₁ ≠ s.cur c₂) ∧
  (∀ c, s.ready (s.cur c) = false) ∧
  (∀ c t, s.on c = some t → t ≠ s.cur c → s.owner = some c ∧ ∀ c', s.cur c' ≠ t)

theorem inv_init : Inv init := by
  refine ⟨?_, ?_, ?_⟩
  · intro c₁ c₂ h
    exact h
  · intro c
    rfl
  · intro c t h
    simp [init] at h

theorem inv_step {s s' : St} (hs : Inv s) (st : Step s s') : Inv s' := by
  obtain ⟨h1, h2, h3⟩ := hs
  cases st with
  | trap c _hc =>
    refine ⟨h1, h2, ?_⟩
    intro x t hx hne
    dsimp only at hx hne ⊢
    by_cases hxc : x = c
    · rw [hxc, upd_eq] at hx
      rw [hxc] at hne
      exact absurd (Option.some.inj hx).symm hne
    · rw [upd_ne _ _ hxc] at hx
      exact h3 x t hx hne
  | lock c hc =>
    refine ⟨h1, h2, ?_⟩
    intro x t hx hne
    dsimp only at hx hne ⊢
    have ho := (h3 x t hx hne).1
    rw [hc] at ho
    cases ho
  | pick c t back hown hon hr =>
    have hne : ∀ x, s.cur x ≠ t := by
      intro x hx
      have h := h2 x
      rw [hx, hr] at h
      cases h
    refine ⟨?_, ?_, ?_⟩
    · intro c₁ c₂ h12
      dsimp only
      by_cases ha : c₁ = c
      · have hb : c₂ ≠ c := fun hb => h12 (ha.trans hb.symm)
        rw [ha, upd_eq, upd_ne _ _ hb]
        exact fun h => hne c₂ h.symm
      · rw [upd_ne _ _ ha]
        by_cases hb : c₂ = c
        · rw [hb, upd_eq]
          exact hne c₁
        · rw [upd_ne _ _ hb]
          exact h1 c₁ c₂ h12
    · intro x
      dsimp only
      by_cases ha : x = c
      · rw [ha, upd_eq, upd_eq]
      · rw [upd_ne _ _ ha, upd_ne _ _ (hne x), upd_ne _ _ (h1 x c ha)]
        exact h2 x
    · intro x u hx hu
      dsimp only at hx hu ⊢
      by_cases ha : x = c
      · rw [ha] at hx hu ⊢
        rw [upd_eq] at hu
        rw [hon] at hx
        have hu' : s.cur c = u := Option.some.inj hx
        refine ⟨hown, ?_⟩
        intro c'
        by_cases hb : c' = c
        · rw [hb, upd_eq]
          exact fun h => hu h.symm
        · rw [upd_ne _ _ hb, ← hu']
          exact h1 c' c hb
      · rw [upd_ne _ _ ha] at hu
        have ho := (h3 x u hx hu).1
        rw [hown] at ho
        exact absurd (Option.some.inj ho).symm ha
  | jump c _hc =>
    refine ⟨h1, h2, ?_⟩
    intro x t hx hne
    dsimp only at hx hne ⊢
    by_cases hxc : x = c
    · rw [hxc, upd_eq] at hx
      rw [hxc] at hne
      exact absurd (Option.some.inj hx).symm hne
    · rw [upd_ne _ _ hxc] at hx
      exact h3 x t hx hne
  | release c hown hon =>
    refine ⟨h1, h2, ?_⟩
    intro x t hx hne
    dsimp only at hx hne ⊢
    have ho := (h3 x t hx hne).1
    rw [hown] at ho
    have hxc : c = x := Option.some.inj ho
    rw [← hxc] at hx hne
    exact absurd (hon t hx) hne
  | iret c _hon =>
    refine ⟨h1, h2, ?_⟩
    intro x t hx hne
    dsimp only at hx hne ⊢
    by_cases hxc : x = c
    · rw [hxc, upd_eq] at hx
      cases hx
    · rw [upd_ne _ _ hxc] at hx
      exact h3 x t hx hne
  | wake t ht =>
    refine ⟨h1, ?_, h3⟩
    intro x
    dsimp only
    rw [upd_ne _ _ (ht x)]
    exact h2 x

theorem reachable_inv {s : St} (h : Reachable s) : Inv s := by
  induction h with
  | init => exact inv_init
  | step _ st ih => exact inv_step ih st

/-- **Dos núcleos nunca están sobre la pila del mismo hilo.** -/
theorem stacks_exclusive {s : St} (h : Reachable s) {c₁ c₂ t : Nat} (hne : c₁ ≠ c₂)
    (h₁ : s.on c₁ = some t) (h₂ : s.on c₂ = some t) : False := by
  obtain ⟨i1, _, i3⟩ := reachable_inv h
  by_cases e₁ : t = s.cur c₁
  · by_cases e₂ : t = s.cur c₂
    · exact i1 c₁ c₂ hne (e₁.symm.trans e₂)
    · exact (i3 c₂ t h₂ e₂).2 c₁ e₁.symm
  · by_cases e₂ : t = s.cur c₂
    · exact (i3 c₁ t h₁ e₁).2 c₂ e₂.symm
    · have o₁ := (i3 c₁ t h₁ e₁).1
      have o₂ := (i3 c₂ t h₂ e₂).1
      rw [o₁] at o₂
      exact hne (Option.some.inj o₂)

/-- Un hilo listo no está en uso por ningún núcleo salvo el que tiene el
lock: quien lo elige (con el lock) es el único que puede estar sobre su
pila, y solo si es el que lo acaba de dejar. -/
theorem ready_free {s : St} (h : Reachable s) {c c' t : Nat} (hown : s.owner = some c)
    (hr : s.ready t = true) (hc : c' ≠ c) : s.on c' ≠ some t := by
  obtain ⟨_, i2, i3⟩ := reachable_inv h
  intro ho
  have hcur : t ≠ s.cur c' := by
    intro e
    have h' := i2 c'
    rw [← e, hr] at h'
    cases h'
  have o := (i3 c' t ho hcur).1
  rw [hown] at o
  exact hc (Option.some.inj o).symm

end Nsos.SmpModel
