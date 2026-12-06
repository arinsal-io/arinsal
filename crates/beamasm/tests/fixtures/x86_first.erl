-module(x86_first).
-export([id/1, second/2, head/1, tail/1, sel/1, elem2/1, swap/2, same/2]).

id(X) -> X.
second(_, B) -> B.
head([H | _]) -> H.
tail([_ | T]) -> T.
sel(a) -> 1;
sel(b) -> 2;
sel(c) -> 3;
sel(_) -> 0.
elem2({_, B}) -> B.
swap(A, B) -> id2(B, A).
id2(X, _) -> X.
same(X, X) -> yes;
same(_, _) -> no.
