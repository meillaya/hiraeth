defmodule Mix.Tasks.Hiraeth.Export do
  @moduledoc """
  Renders the public catalogue to static HTML.

  Usage: mix hiraeth.export [--out priv/static/site] [--limit N]
  """
  use Mix.Task
  @shortdoc "Render the public catalogue to static files"

  alias HiraethWeb.PublicCatalog

  @impl Mix.Task
  def run(args) do
    Mix.Task.run("app.start")

    {opts, _, _} =
      OptionParser.parse(args, strict: [out: :string, limit: :integer])

    out = Keyword.get(opts, :out, "priv/static/site")
    limit = Keyword.get(opts, :limit, 0)
    File.mkdir_p!(out)

    paths = paths(limit)
    started = System.monotonic_time(:millisecond)

    results =
      paths
      |> Task.async_stream(&export(&1, out), max_concurrency: 4, timeout: :infinity)
      |> Enum.map(fn {:ok, r} -> r end)

    elapsed = System.monotonic_time(:millisecond) - started
    ok = Enum.count(results, &match?({:ok, _}, &1))
    failed = Enum.count(results, &match?({:error, _, _}, &1))

    files =
      Path.wildcard(Path.join(out, "**/*.html"))
      |> Enum.map(&File.stat!(&1).size)
      |> Enum.sum()

    Mix.shell().info(
      "exported #{ok} pages (#{failed} failed) in #{elapsed}ms, #{div(files, 1024)} KiB html"
    )

    results
    |> Enum.filter(&match?({:error, _, _}, &1))
    |> Enum.take(30)
    |> Enum.each(fn {:error, path, reason} ->
      Mix.shell().info("failed #{path} — #{inspect(reason)}")
    end)

    copy_client_assets(out)
    write_index(out)

    if limit == 0 do
      inject_runtime(out)
      rewrite_cover_base(out)
      write_redirects(out, paths)
      write_sitemap(out, paths)
    end
  end

  defp paths(limit) do
    books = PublicCatalog.all_book_slugs()

    book_paths =
      books
      |> Enum.map(&"/books/#{&1}")
      |> maybe_limit(limit)

    list_paths =
      [
        "/",
        "/browse",
        "/publishers",
        "/series",
        "/contributors",
        "/contributors?role=author",
        "/contributors?role=translator",
        "/shelf",
        "/search"
      ] ++
        Enum.map(PublicCatalog.publishers(), &"/publishers/#{&1.slug}") ++
        Enum.map(PublicCatalog.series(), &"/series/#{&1.slug}")

    list_paths ++ book_paths
  end

  defp maybe_limit(paths, 0), do: paths
  defp maybe_limit(paths, n), do: Enum.take(paths, n)

  defp export(path, out) do
    conn = Plug.Test.conn(:get, path)
    conn = HiraethWeb.Endpoint.call(conn, [])

    cond do
      conn.status in 200..299 ->
        file = Path.join(out, file_for(path))
        File.mkdir_p!(Path.dirname(file))
        File.write!(file, conn.resp_body)
        {:ok, path}

      true ->
        {:error, path, conn.status}
    end
  rescue
    e -> {:error, path, Exception.message(e)}
  end

  defp file_for("/"), do: "index.html"

  defp file_for("/browse"), do: "browse/index.html"

  # Filesystems cap a path component at 255 bytes. Some edition slugs exceed
  # that, so shorten the segment and record a redirect from the canonical URL.
  @max_segment 120

  defp file_for(path) do
    {path_part, query} = split_query(path)

    segments =
      path_part
      |> String.trim_leading("/")
      |> String.split("/")
      |> Enum.map(&shorten/1)
      |> then(fn parts ->
        if query, do: List.update_at(parts, -1, &"#{&1}-#{query}"), else: parts
      end)

    Path.join(segments ++ ["index.html"])
  end

  defp shorten(segment) when byte_size(segment) <= @max_segment, do: segment

  defp shorten(segment) do
    hash = :crypto.hash(:sha256, segment) |> Base.encode16(case: :lower) |> binary_part(0, 12)
    prefix = String.slice(segment, 0, @max_segment - 13)
    "#{prefix}-#{hash}"
  end

  defp redirects(paths) do
    Enum.flat_map(paths, fn path ->
      {path_part, _query} = split_query(path)

      segments = path_part |> String.trim_leading("/") |> String.split("/")
      short = Enum.map_join(segments, "/", &shorten/1)

      if short != String.trim_leading(path_part, "/") do
        ["/#{String.trim_leading(path_part, "/")} /#{short}/ 301"]
      else
        []
      end
    end)
  end

  defp split_query(path) do
    case String.split(path, "?", parts: 2) do
      [p, q] -> {p, String.replace(q, "=", "-")}
      [p] -> {p, nil}
    end
  end

  defp copy_client_assets(out) do
    File.mkdir_p!(Path.join(out, "assets/js"))

    File.cp!(
      "assets/static/catalog.js",
      Path.join(out, "assets/js/catalog-static.js")
    )
  end

  defp write_index(out) do
    books = all_books()

    payload =
      Jason.encode!(%{
        books:
          Enum.map(books, fn book ->
            %{
              s: book.slug,
              t: book.title,
              a: author_line(book),
              p: book.publisher,
              ps: book.publisher_slug,
              y: book.year,
              i: book.isbn,
              c: book.series_titles,
              f: Enum.map(book.formats || [], fn f -> f[:format_label] || f[:format] end),
              co: cover_path(book)
            }
          end)
      })

    File.write!(Path.join(out, "catalog.json"), payload)
    Mix.shell().info("index: #{length(books)} books, #{div(byte_size(payload), 1024)} KiB")
  end

  defp all_books do
    first = PublicCatalog.book_page(%{}, 1, 100)
    pages = first.total_pages || 1

    1..pages
    |> Enum.flat_map(fn page ->
      if page == 1, do: first.entries, else: PublicCatalog.book_page(%{}, page, 100).entries
    end)
  end

  defp author_line(book) do
    (book.authors || [])
    |> Enum.map(& &1[:name])
    |> Enum.reject(&is_nil/1)
    |> Enum.join(", ")
  end

  defp cover_path(%{cover: nil}), do: nil

  defp cover_path(%{cover: cover}) do
    path = cover.thumbnail_file_path || cover.cached_file_path
    if is_binary(path), do: "/covers/cache/#{Path.basename(path)}"
  end

  defp inject_runtime(out) do
    tag = ~s(<script src="/assets/js/catalog-static.js" defer></script>)

    Enum.each(["browse/index.html", "search/index.html"], fn file ->
      path = Path.join(out, file)

      if File.exists?(path) do
        html = File.read!(path)
        File.write!(path, String.replace(html, "</body>", tag <> "</body>", global: false))
      end
    end)
  end

  defp rewrite_cover_base(out) do
    case System.get_env("HIRAETH_COVER_BASE_URL") do
      nil ->
        :ok

      "" ->
        :ok

      base ->
        for path <- Path.wildcard(Path.join(out, "**/*.html")) do
          html = File.read!(path)
          File.write!(path, String.replace(html, "/covers/cache/", base <> "/covers/cache/"))
        end
    end
  end

  defp write_redirects(out, paths) do
    body = paths |> redirects() |> Enum.join("\n")
    if body != "", do: File.write!(Path.join(out, "_redirects"), body <> "\n")
  end

  defp write_sitemap(out, paths) do
    body =
      Enum.map_join(paths, "\n", fn path ->
        "<url><loc>#{path}</loc></url>"
      end)

    File.write!(
      Path.join(out, "sitemap.xml"),
      "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n#{body}\n</urlset>\n"
    )
  end
end
