%% Beyond erts: the loops of `tier2_arith.rs`. Every operation runs in a self tail-call loop of
%% its own, the shape whose region the install rule admits; `tier2_arith_run` drives them.
-module(tier2_arith).
-compile([export_all, nowarn_export_all]).


%% A hot loop per operation: a self tail call that applies it to every element and
%% accumulates the results.
-define(LOOP(Name, Pat, Expr),
        Name([Pat | T], Acc) -> Name(T, [Expr | Acc]); Name([], Acc) -> Acc).

%% Body operations.
?LOOP(add, {A, B}, A + B).
?LOOP(sub, {A, B}, A - B).
?LOOP(mul, {A, B}, A * B).
?LOOP(idiv, {A, B}, A div B).
?LOOP(irem, {A, B}, A rem B).
?LOOP(band_, {A, B}, A band B).
?LOOP(bor_, {A, B}, A bor B).
?LOOP(bxor_, {A, B}, A bxor B).
?LOOP(bsl_, {A, B}, A bsl B).
?LOOP(bsr_, {A, B}, A bsr B).
?LOOP(neg, A, -A).
?LOOP(bnot_, A, bnot A).

%% Guard operations: a failing operation makes the guard false.
?LOOP(g_add, {A, B}, if A + B > 0 -> pos; true -> other end).
?LOOP(g_sub, {A, B}, if A - B > 0 -> pos; true -> other end).
?LOOP(g_mul, {A, B}, if A * B > 0 -> pos; true -> other end).
?LOOP(g_div, {A, B}, if A div B > 0 -> pos; true -> other end).
?LOOP(g_rem, {A, B}, if A rem B > 0 -> pos; true -> other end).
?LOOP(g_band, {A, B}, if A band B > 0 -> pos; true -> other end).
?LOOP(g_bor, {A, B}, if A bor B > 0 -> pos; true -> other end).
?LOOP(g_bxor, {A, B}, if A bxor B > 0 -> pos; true -> other end).
?LOOP(g_bsl, {A, B}, if A bsl B > 0 -> pos; true -> other end).
?LOOP(g_bsr, {A, B}, if A bsr B > 0 -> pos; true -> other end).
?LOOP(g_neg, A, if -A > 0 -> pos; true -> other end).
?LOOP(g_bnot, A, if bnot A > 0 -> pos; true -> other end).

%% Constant operands.
?LOOP(add_c, A, A + 3).
?LOOP(sub_c, A, A - 3).
?LOOP(mul_c, A, A * 3).
?LOOP(div_c, A, A div 3).
?LOOP(rem_c, A, A rem 3).
?LOOP(band_c, A, A band 7).
?LOOP(bor_c, A, A bor 8).
?LOOP(bxor_c, A, A bxor 5).
?LOOP(bsl_c, A, A bsl 3).
?LOOP(bsr_c, A, A bsr 3).
?LOOP(div_m1, A, A div -1).
?LOOP(bsl_60, A, A bsl 60).
?LOOP(c_sub, A, 10 - A).

%% The result of an op, proved small by its overflow check, feeds later ops without a tag
%% test; the tuple construction holds the arithmetic results.
?LOOP(chain, {A, B}, begin C = A + B, D = C * 2, E = D - A, {C, D, E} end).
?LOOP(chain2, {A, B}, begin X = A + B, Y = X + 1, Z = Y band 255, Z - X end).
?LOOP(cmp_after, {A, B}, begin C = A - B, if C < 10 -> {lt, C}; true -> {ge, C} end end).
%% After a small `+`, each operand is known small only within its own range: a later test on
%% the wider operand is not decided by the narrower one's range.
?LOOP(range_l, {A, B}, if is_integer(A), A >= 0, A =< 5 ->
                              C = A + B, if B > 100 -> {big, C}; true -> {small, C} end;
                          true -> other end).
?LOOP(range_r, {A, B}, if is_integer(B), B >= 0, B =< 5 ->
                              C = A + B, if A > 100 -> {big, C}; true -> {small, C} end;
                          true -> other end).
%% The right operand of a constant-left `-` keeps its own range afterwards: `B` is not the
%% constant, so `V < B` stays a run-time compare (`rand:exsss_uniform/2`'s range check).
?LOOP(cmp_rhs_after, {A, B}, begin
                                 V = A band 16#3ffffffffffffff,
                                 M = (1 bsl 58) - B,
                                 if 0 =< M -> if V < B -> {lt, V}; true -> {ge, V} end;
                                    true -> big
                                 end
                             end).

%% A counting loop: its typed accumulator leaves the small range or meets another type.
loop(N, Acc) when N > 0 -> loop(N - 1, Acc + N);
loop(_, Acc) -> Acc.
