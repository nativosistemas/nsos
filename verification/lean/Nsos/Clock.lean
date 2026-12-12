/-!
# El reloj fino es un derecho (`clock_monotonic`, `Clock`)

Modelo de la syscall `clock_monotonic` desde que el reloj fino pide una
capacidad (punto 1 de `docs/amenazas.md`, canales laterales). Se escribió
junto con el código: `nsos_kcore::clock::coarse` y `syscall::clock` en el
kernel.

Medir tiempos con precisión de nanosegundos es la base de los canales
laterales de tiempo. Sin la capacidad `Clock`, una cell recibe el tiempo
redondeado hacia abajo a un múltiplo de `G` (1 ms, `CLOCK_COARSE_NS`); con
una capacidad `Clock` con `READ`, el tiempo exacto. Cualquier otro handle es
un error, nunca el valor fino.

## Qué se demuestra

* `coarse_le`, `lt_coarse_add`, `coarse_mod`: el valor grueso no pasa del
  verdadero, está a menos de un grano y es múltiplo del grano.
* `coarse_mono`: si el reloj verdadero no retrocede, el grueso tampoco (los
  plazos siguen andando).
* `coarse_same_granule`: dos instantes del mismo grano dan lo mismo; adentro
  del grano no se ve nada.
* `coarse_whole_granules`: si pasaron al menos `k` granos enteros, el reloj
  grueso avanzó al menos eso (un plazo de `wait` medido con el reloj grueso
  no parece vencido antes de tiempo).
* `fine_needs_clock`: un valor que no es múltiplo del grano solo sale con
  una capacidad `Clock` con `READ`.

Las mismas propiedades de `coarse` las demuestra Kani sobre el código Rust
(`crates/kcore/src/clock.rs`).

## Abstracciones

* El tiempo es un natural; el kernel lo lee del contador de la CPU, que las
  cells no pueden leer solas (CR4.TSD en x86_64, `CNTKCTL_EL1` en ARM64:
  lo prueba la cell `reloj` en QEMU).
* Que el handle nombre un `Clock` con `READ` lo resuelve la CSpace
  (`CSpace.lean`); acá el handle ya es su objeto y sus derechos.
* Los canales que quedan (plazos de `wait`, contar vueltas entre dos granos)
  están en `docs/amenazas.md`; este modelo no los cierra.

## Mutaciones que rompen la demostración

Redondear hacia arriba (`coarse_le`), no redondear (`coarse_mod`), dar el
reloj fino con un reloj sin `READ` o con cualquier capacidad
(`fine_needs_clock`).
-/

namespace Nsos.ClockModel

/-- El grano del reloj sin la capacidad: 1 ms en nanosegundos. -/
def G : Nat := 1000000

/-- El tiempo redondeado hacia abajo a un múltiplo de `G`. -/
def coarse (t : Nat) : Nat := t - t % G

theorem coarse_le (t : Nat) : coarse t ≤ t := by
  simp only [coarse]; omega

theorem lt_coarse_add (t : Nat) : t < coarse t + G := by
  simp only [coarse, G]; omega

theorem coarse_mod (t : Nat) : coarse t % G = 0 := by
  simp only [coarse, G]; omega

theorem coarse_mono {a b : Nat} (h : a ≤ b) : coarse a ≤ coarse b := by
  simp only [coarse, G]; omega

theorem coarse_same_granule {a b : Nat} (h : a ≤ b) (hb : b < coarse a + G) :
    coarse b = coarse a := by
  simp only [coarse, G] at *; omega

theorem coarse_whole_granules {a b k : Nat} (h : a + k * G ≤ b) :
    coarse a + k * G ≤ coarse b := by
  simp only [coarse, G] at *; omega

/-- El argumento de `clock_monotonic`, ya resuelto por la CSpace. -/
inductive Arg where
  /-- `h` = 0: sin capacidad. -/
  | none
  /-- Una capacidad `Clock`, con `READ` o sin él. -/
  | clock (read : Bool)
  /-- Un handle inválido o de otro tipo. -/
  | other

/-- Lo que devuelve `clock_monotonic` en el instante `now` (`none`: error). -/
def read (now : Nat) : Arg → Option Nat
  | .none => some (coarse now)
  | .clock true => some now
  | .clock false => none
  | .other => none

/-- Un valor que no es múltiplo del grano solo sale con un `Clock` con
`READ`. -/
theorem fine_needs_clock {now v : Nat} {a : Arg} (hr : read now a = some v)
    (hv : v % G ≠ 0) : a = .clock true := by
  cases a with
  | none =>
    simp only [read, Option.some.injEq] at hr
    subst hr
    exact absurd (coarse_mod now) hv
  | clock r =>
    cases r
    · simp [read] at hr
    · rfl
  | other => simp [read] at hr

/-- Sin la capacidad, lo que se lee siempre es múltiplo del grano. -/
theorem without_clock_coarse (now : Nat) : ∃ v, read now .none = some v ∧ v % G = 0 :=
  ⟨coarse now, rfl, coarse_mod now⟩

end Nsos.ClockModel
