defmodule HiraethWeb.SeriesPage do
  @moduledoc "Server-rendered collection detail body."

  use HiraethWeb, :html

  alias HiraethWeb.CatalogComponents

  attr :series, :map, required: true

  def series_detail(assigns) do
    ~H"""
    <div id="series-detail-shell">
      <header class="sb-pagehead">
        <p class="sb-kicker">Collection</p>
        <h1 id="series-title">{@series.title}</h1>
        <p class="sb-pagehead__meta">
          <span><strong>{format_count(@series.editions_count)}</strong> books</span>
          <span :if={@series.publisher}>
            <a href={~p"/publishers/#{@series.publisher_slug}"}>{@series.publisher}</a>
          </span>
        </p>
      </header>

      <section id="series-editions" class="sb-pressworks">
        <div class="sb-sectionhead">
          <h2>Books</h2>
        </div>
        <div id="series-editions-stream" class="sb-grid sb-grid--press">
          <CatalogComponents.sb_book_card
            :for={book <- @series.editions}
            book={book}
            id_prefix="series-detail-edition"
          />
        </div>
      </section>
    </div>
    """
  end

  defp format_count(count) when is_integer(count) do
    count |> Integer.to_string() |> String.replace(~r/\B(?=(\d{3})+(?!\d))/, ",")
  end

  defp format_count(count), do: to_string(count)
end
