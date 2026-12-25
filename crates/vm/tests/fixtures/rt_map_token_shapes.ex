defmodule MtfPoint do
  defstruct a: 0, b: 0, c: nil, seen: []
end

defmodule MtfShapes do
  # Every shape gets a map or struct with keys a, b, c, seen and a list of integers, keeps
  # versions with keep/1 and returns the last one; main/0 compares each kept version with the
  # text it had when it was kept.
  def keep(m) do
    Process.put(:held, [{m, :erlang.term_to_binary(m, [:deterministic])} | Process.get(:held)])
    m
  end

  def shapes do
    [
      reduce_struct: fn s, xs -> Enum.reduce(xs, s, fn x, acc -> %{acc | a: x, b: acc.a} end) end,
      reduce_keep: fn s, xs ->
        Enum.reduce(xs, s, fn x, acc ->
          acc = %{acc | a: acc.a + x}
          if rem(x, 7) == 0, do: keep(acc), else: acc
        end)
      end,
      for_reduce: fn s, xs ->
        for x <- xs, rem(x, 3) != 0, reduce: s do
          acc -> %{acc | b: x, c: {x, acc.b}}
        end
      end,
      for_reduce_two: fn s, xs ->
        for x <- xs, y <- [1, 2, 3], reduce: s do
          acc when y == 2 -> keep(%{acc | b: x + y})
          acc -> %{acc | b: x * y, a: acc.b}
        end
      end,
      for_reduce_clause: fn s, xs ->
        for x <- xs, reduce: s do
          %{a: a} = acc when rem(a, 5) == 4 -> keep(acc)
                                               %{acc | a: a + 1}
          acc -> Map.put(acc, :a, acc.a + rem(x, 3) + 1)
        end
      end,
      for_binary: fn s, xs ->
        for <<x <- :erlang.list_to_binary(xs)>>, reduce: s do
          acc -> %{acc | a: x, b: [x | List.wrap(acc.c)]}
        end
      end,
      map_update: fn s, xs ->
        Enum.reduce(xs, s, fn x, acc ->
          acc |> Map.update!(:a, &(&1 + x)) |> Map.update(:b, 0, fn b -> {x, elem_or(b)} end)
        end)
      end,
      update_in_: fn s, xs ->
        Enum.reduce(xs, s, fn x, acc ->
          acc = put_in(acc.a, x)
          if rem(x, 9) == 0, do: keep(acc)
          update_in(acc.b, fn _ -> x end)
        end)
      end,
      reduce_while: fn s, xs ->
        Enum.reduce_while(xs, s, fn x, acc ->
          acc = %{acc | a: x}
          if x > 180, do: {:halt, keep(acc)}, else: {:cont, %{acc | b: x}}
        end)
      end,
      stream: fn s, xs ->
        xs |> Stream.map(&(&1 + 1)) |> Stream.filter(&(rem(&1, 2) == 0))
        |> Enum.reduce(s, fn x, acc -> %{acc | a: x, c: acc.a} end)
      end,
      map_reduce: fn s, xs ->
        {ys, s} = Enum.map_reduce(xs, s, fn x, acc -> {acc, %{acc | a: x}} end)
        Enum.each(ys, &keep/1)
        s
      end,
      scan: fn s, xs ->
        ys = Enum.scan([s | xs], fn x, acc -> %{acc | b: x} end)
        Enum.each(ys, &keep/1)
        List.last(ys)
      end,
      range_step: fn s, xs ->
        Enum.reduce(1..length(xs)//3, s, fn x, acc -> %{acc | a: x, b: acc.a} end)
      end,
      over_map: fn s, xs ->
        Enum.reduce(Map.new(xs, &{&1, &1 * 2}) |> Enum.sort(), s, fn {k, v}, acc ->
          %{acc | a: k, b: v}
        end)
      end,
      nested: fn s, xs ->
        Enum.reduce(xs, s, fn x, acc ->
          inner = Enum.reduce(1..3, acc, fn y, i -> %{i | b: y + x} end)
          if rem(x, 11) == 0, do: keep(inner)
          %{acc | a: inner.b}
        end)
      end,
      raise_mid: fn s, xs ->
        Enum.reduce(xs, s, fn x, acc ->
          acc = %{acc | a: x}
          try do
            if rem(x, 13) == 0, do: raise(ArgumentError, "x"), else: %{acc | b: x}
          rescue
            ArgumentError -> keep(acc); %{acc | c: x}
          end
        end)
      end,
      rec: fn s, xs -> rec(xs, s) end,
      capture: fn s, xs ->
        Enum.reduce(xs, s, fn x, acc ->
          f = fn -> acc end
          new = %{acc | a: x}
          if rem(x, 17) == 0, do: keep(f.())
          new
        end)
      end,
      seen: fn s, xs ->
        for x <- xs, reduce: s do
          acc -> %{acc | seen: [Map.get(acc, :a) | Enum.take(Map.get(acc, :seen), 3)], a: x}
        end
      end
    ]
  end

  defp elem_or({_, _} = t), do: tuple_size(t)
  defp elem_or(x), do: x
  defp rec([], s), do: s
  defp rec([x | t], %MtfPoint{} = s) when rem(x, 5) == 0, do: rec(t, %MtfPoint{keep(s) | a: x})
  defp rec([x | t], s), do: rec(t, %{s | a: x, b: x})

  def main do
    for r <- 1..20, {name, f} <- shapes(), kind <- [:struct, :map], heap <- [233, 200_000] do
      me = self()
      :erlang.spawn_opt(fn ->
        Process.put(:held, [])
        xs = for i <- 1..(rem(r * 37, 90) + 5), do: rem(i * (r + 6), 251)
        s0 = %MtfPoint{a: r, b: 0, c: nil, seen: []}
        s = keep(if kind == :struct, do: s0, else: Map.from_struct(s0))
        out = f.(s, xs)
        held = Process.get(:held)
        changed = Enum.count(held, fn {m, t} -> :erlang.term_to_binary(m, [:deterministic]) != t end)
        send(me, {:r, changed, :erlang.phash2({canon(out), Enum.map(held, fn {m, _} -> canon(m) end)})})
      end, [min_heap_size: heap])
      receive do
        {:r, changed, h} -> IO.puts("#{r} #{name} #{kind} #{heap} changed=#{changed} #{h}")
      end
    end
  end

  defp canon(m), do: m |> Map.delete(:__struct__) |> Enum.sort()
end
