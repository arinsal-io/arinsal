defmodule Tier2SqlScan do
  # Tokens of a SQL text: code, strings, quoted names, comments and dollar-quoted bodies.
  def tokens(sql) when is_binary(sql), do: sql |> scan([], []) |> Enum.reverse()

  defp scan(<<>>, current, tokens), do: flush(current, tokens)
  defp scan(<<?', rest::binary>>, current, tokens), do: quoted(rest, ?', [?'], :string, flush(current, tokens))
  defp scan(<<?", rest::binary>>, current, tokens), do: quoted(rest, ?", [?"], :quoted, flush(current, tokens))
  defp scan(<<"--", rest::binary>>, current, tokens), do: line_comment(rest, [?-, ?-], flush(current, tokens))

  defp scan(<<?$, rest::binary>>, current, tokens) do
    case dollar_tag(rest) do
      {:ok, tag, rest} -> dollar(rest, tag, [tag, ?$], flush(current, tokens))
      :error -> scan(rest, [?$ | current], tokens)
    end
  end

  defp scan(<<char, rest::binary>>, current, tokens), do: scan(rest, [char | current], tokens)

  defp flush([], tokens), do: tokens
  defp flush(current, tokens), do: [{:code, text(current)} | tokens]

  defp emit(kind, current, tokens), do: [{kind, text(current)} | tokens]

  defp quoted(<<>>, _quote, current, kind, tokens), do: emit(kind, current, tokens)
  defp quoted(<<q, q, rest::binary>>, q, current, kind, tokens), do: quoted(rest, q, [q, q | current], kind, tokens)
  defp quoted(<<q, rest::binary>>, q, current, kind, tokens), do: scan(rest, [], emit(kind, [q | current], tokens))
  defp quoted(<<char, rest::binary>>, q, current, kind, tokens), do: quoted(rest, q, [char | current], kind, tokens)

  defp line_comment(<<>>, current, tokens), do: emit(:comment, current, tokens)
  defp line_comment(<<?\n, rest::binary>>, current, tokens), do: scan(rest, [], emit(:comment, [?\n | current], tokens))
  defp line_comment(<<char, rest::binary>>, current, tokens), do: line_comment(rest, [char | current], tokens)

  defp dollar_tag(rest) do
    case Regex.run(~r/^([A-Za-z_][A-Za-z0-9_]*)?\$/, rest) do
      [match, tag] -> {:ok, "#{tag}$", binary_part(rest, byte_size(match), byte_size(rest) - byte_size(match))}
      [match] -> {:ok, "$", binary_part(rest, byte_size(match), byte_size(rest) - byte_size(match))}
      nil -> :error
    end
  end

  defp dollar(<<>>, _tag, current, tokens), do: emit(:dollar, current, tokens)

  defp dollar(<<?$, rest::binary>> = all, tag, current, tokens) do
    size = byte_size(tag)

    case rest do
      <<^tag::binary-size(^size), after_tag::binary>> -> scan(after_tag, [], emit(:dollar, [tag, ?$ | current], tokens))
      _ ->
        <<char, rest::binary>> = all
        dollar(rest, tag, [char | current], tokens)
    end
  end

  defp dollar(<<char, rest::binary>>, tag, current, tokens), do: dollar(rest, tag, [char | current], tokens)

  defp text(current), do: current |> Enum.reverse() |> IO.iodata_to_binary()

  # The highest `$n` of the code and the cast beside each (`$1::bigint`).
  def placeholder_info(sql) do
    sql
    |> tokens()
    |> Enum.reduce({0, %{}}, fn
      {:code, code}, acc -> scan_info(code, acc)
      {_kind, _text}, acc -> acc
    end)
  end

  defp scan_info(<<>>, acc), do: acc
  defp scan_info(<<?$, digit, rest::binary>>, acc) when digit in ?0..?9, do: scan_number(rest, acc, digit - ?0)
  defp scan_info(<<_char, rest::binary>>, acc), do: scan_info(rest, acc)

  defp scan_number(<<digit, rest::binary>>, acc, n) when digit in ?0..?9, do: scan_number(rest, acc, n * 10 + digit - ?0)

  defp scan_number(rest, {max, hints}, n) do
    acc = {max(max, n), hints}

    case cast(rest) do
      {:ok, type, rest} -> scan_info(rest, {elem(acc, 0), Map.put(hints, n, type)})
      :none -> scan_info(rest, acc)
    end
  end

  defp cast(<<"::", rest::binary>>) do
    case word(rest, []) do
      {"", _rest} -> :none
      {word, rest} -> {:ok, String.downcase(word), rest}
    end
  end

  defp cast(_rest), do: :none

  defp word(<<char, rest::binary>>, acc) when char in ?a..?z or char in ?A..?Z or char in ?0..?9 or char == ?_,
    do: word(rest, [char | acc])

  defp word(rest, acc), do: {acc |> Enum.reverse() |> List.to_string(), rest}

  # `n` calls of each function on each input: the results of the last call, and whether
  # every call gave the same result.
  def run(n) do
    inputs = [
      "SELECT $1::bigint + $2::bigint AS sum",
      "AB$CD",
      "x$$y",
      "$",
      "SELECT 'it''s $1', \"a$b\" -- $2\n, $tag$ body $1 $tag$, $3::TEXT",
      String.duplicate("ab$1::int ", 300)
    ]

    for f <- [:tokens, :placeholder_info], input <- inputs do
      results = for _ <- 1..n, uniq: true, do: apply(__MODULE__, f, [input])
      {f, input, results}
    end
  end
end
