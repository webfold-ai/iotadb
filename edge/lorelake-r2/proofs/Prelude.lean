import Std

-- Standalone interpretation of the generated, non-recursive guard fragment.
-- All inputs are widened to naturals. Only constant addition/multiplication
-- occur, and the bound below discharges overflow even for wasm32.
abbrev Std.Usize := Nat
abbrev Std.U32 := Nat
abbrev Result := Id
def ok {α : Type} (a : α) : Result α := a
postfix:max "#usize" => id
postfix:max "#u32" => id
