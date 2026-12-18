// One request for all placements. This endpoint does not record a page view.
let refreshing = false;
async function refresh() {
  if (refreshing || document.hidden) return;
  refreshing = true;
  try {
    const response = await fetch("/traffic/today.json", { cache: "no-store" });
    if (!response.ok) return;
    const totals = await response.json();
    for (const cell of document.querySelectorAll(".traffic-live [data-counter]")) {
      const value = totals[cell.dataset.counter];
      if (typeof value === "string" && cell.textContent !== value) cell.textContent = value;
    }
  } catch {
    // Keep the last successful reading while offline.
  } finally {
    refreshing = false;
  }
}
refresh();
document.addEventListener("visibilitychange", refresh);
setInterval(refresh, 15000);
