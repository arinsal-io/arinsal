# Runs the examples in the documentation of the installed Elixir and OTP modules.
# usage: elixir doc_examples.exs elixir | elixir doc_examples.exs otp <app or module> ...
# Prints one line for each module, so that the outputs of two runtimes can be compared.
defmodule DocExamples do
  def elixir do
    ExUnit.start(autorun: false, seed: 0, formatters: [ExUnit.CLIFormatter])
    root = Path.expand("..", to_string(:code.lib_dir(:elixir)))

    # Not mix: the example of Mix.install/2 downloads Hex and loads it.
    for app <- ~w(elixir eex ex_unit iex logger),
        beam <- Enum.sort(Path.wildcard("#{root}/#{app}/ebin/Elixir.*.beam")),
        module = beam |> Path.basename(".beam") |> String.to_atom(),
        match?({:docs_v1, _, _, _, _, _, _}, Code.fetch_docs(module)) do
      name = Module.concat(DocExamples, module)

      try do
        defmodule name do
          use ExUnit.Case, async: false
          doctest module, import: module == Bitwise
        end
      rescue
        error -> IO.puts("#{inspect(module)}: not a doctest: #{Exception.message(error)}")
      end
    end

    result = ExUnit.run()
    IO.puts("total #{result.total} failures #{result.failures} skipped #{result.skipped}")
  end

  defp modules(name) do
    case :code.lib_dir(String.to_atom(name)) do
      {:error, :bad_name} ->
        [String.to_atom(name)]

      dir ->
        for beam <- Enum.sort(Path.wildcard("#{dir}/ebin/*.beam")),
            do: beam |> Path.basename(".beam") |> String.to_atom()
    end
  end

  # Kernel's documentation opens sockets on all interfaces: run its modules inside a container only.
  def otp(names) do
    for name <- names, module <- modules(name) do
      result =
        try do
          :ct_doctest.module(module, [])
        catch
          kind, reason -> {kind, reason}
        end

      IO.puts("#{name} #{module}: #{inspect(result, limit: 30, printable_limit: 200)}")
    end
  end
end

case System.argv() do
  ["elixir"] -> DocExamples.elixir()
  ["otp" | names] -> DocExamples.otp(names)
end
