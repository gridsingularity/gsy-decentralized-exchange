// Price limits the community client applied per slot: the floor and ceiling its
// bids and offers ramp between, and the tariff components behind them.

import type { MarketPriceLimitsSchema } from '../api/schema';
import type { SlotAgg } from '../lib/aggregate';
import { formatSlot } from '../lib/time';

interface Props {
  limits: MarketPriceLimitsSchema[];
  /** Per-slot trade aggregates, for the traded rate next to its limits. */
  aggregates: SlotAgg[];
  /** time_slot of the grid-selected market, if any (row is highlighted). */
  selectedSlot: number | undefined;
}

const GRID_SOURCE_LABEL = {
  Dynamic: 'dynamic tariff',
  Constant: 'tariff file',
} as const;

export default function PriceLimitsTable({
  limits,
  aggregates,
  selectedSlot,
}: Props) {
  if (limits.length === 0) {
    return <p className="muted">No price limits recorded in this window.</p>;
  }
  const avgRate = new Map(aggregates.map((a) => [a.time_slot, a.avgRatePerKwh]));
  const sorted = [...limits].sort(
    (a, b) =>
      a.time_slot - b.time_slot ||
      a.community_name.localeCompare(b.community_name),
  );
  // The inter-community market holds one record per participating community.
  const perCommunity = new Set(limits.map((l) => l.community_name)).size > 1;

  return (
    <div>
      <p className="caption muted">
        Bids ramp from the floor up to the ceiling over the market window,
        offers the other way. The ceiling is the energy price, plus the grid
        price where one is shown. In the inter-community market each community
        is priced from its own tariff and source. All values per kWh.
      </p>
      <table className="data-table">
        <thead>
          <tr>
            <th>Slot</th>
            {perCommunity && <th>Community</th>}
            <th className="num">Floor</th>
            <th className="num">Ceiling</th>
            <th className="num">Energy</th>
            <th className="num">Grid</th>
            <th>Grid price from</th>
            <th className="num">Avg traded rate</th>
          </tr>
        </thead>
        <tbody>
          {sorted.map((l) => {
            const traded = avgRate.get(l.time_slot) ?? null;
            return (
              <tr
                key={`${l.market_id}:${l.community_name}`}
                className={l.time_slot === selectedSlot ? 'selected' : undefined}
              >
                <td>{formatSlot(l.time_slot)}</td>
                {perCommunity && <td>{l.community_name}</td>}
                <td className="num">{l.min_rate.toFixed(4)}</td>
                <td className="num">{l.max_rate.toFixed(4)}</td>
                <td className="num">{l.energy.toFixed(4)}</td>
                <td className="num">
                  {l.grid === null ? '—' : l.grid.toFixed(4)}
                </td>
                <td>
                  {l.grid_source === null
                    ? '—'
                    : GRID_SOURCE_LABEL[l.grid_source]}
                </td>
                <td className="num">
                  {traded === null ? '—' : traded.toFixed(4)}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}
