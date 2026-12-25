# Unpacks the Hex packages of ./mix.lock into ./deps as `mix deps.get` does.
# usage: elixir unpack_deps.exs <dir with name-version.tar>
[packages] = System.argv()
{lock, _} = Code.eval_file("mix.lock")

# An old entry without the checksum of the archive is not fetched (documentation tools have such).
for {app, entry} when elem(entry, 0) == :hex and tuple_size(entry) == 8 <- lock do
  [:hex, name, version, inner, managers, _deps, repo, outer] = Tuple.to_list(entry)
  {:ok, files} = :erl_tar.extract(~c"#{packages}/#{name}-#{version}.tar", [:memory])
  contents = :proplists.get_value(~c"contents.tar.gz", files)
  dir = "deps/#{app}"
  File.mkdir_p!(dir)
  :ok = :erl_tar.extract({:binary, contents}, [:compressed, cwd: String.to_charlist(dir)])

  manifest = %{
    name: Atom.to_string(name),
    version: version,
    inner_checksum: inner,
    outer_checksum: outer,
    repo: repo,
    managers: managers
  }

  File.write!(Path.join(dir, ".hex"), :erlang.term_to_binary({{:hex, 2, 0}, manifest}))
end
