// Orders placed by a single asset, across the community's slots (Milestone 5).
//
// Rows are pre-filtered in AssetView: only orders whose bid/offer component
// `area_uuid` equals that market's `area_hash` (footgun #1) reach here.

import type { AssetOrderRow } from '../lib/asset';
import { formatSlot } from '../lib/time';

interface Props {
  rows: AssetOrderRow[];
}

export default function AssetOrdersTable({ rows }: Props) {
  if (rows.length === 0) {
    return <p className="muted">No orders for this asset in the window.</p>;
  }

  const sorted = [...rows].sort((a, b) => a.time_slot - b.time_slot);

  return (
    <div>
      <p className="caption muted">
        <code>energy_rate</code> is the price per kWh; the total is{' '}
        <code>energy_rate × energy</code>.
      </p>
      <table className="data-table">
        <thead>
          <tr>
            <th>Slot</th>
            <th>Side</th>
            <th className="num">Energy</th>
            <th className="num">energy_rate (per kWh)</th>
            <th className="num">Limits (floor – ceiling)</th>
            <th className="num">Total</th>
            <th>Status</th>
          </tr>
        </thead>
        <tbody>
          {sorted.map((r) => (
            <tr key={r.id}>
              <td>{formatSlot(r.time_slot)}</td>
              <td>
                <span
                  className={
                    r.side === 'Bid' ? 'pill role-bid' : 'pill role-offer'
                  }
                >
                  {r.side}
                </span>
              </td>
              <td className="num">{r.energy}</td>
              <td className="num">{r.energyRate.toFixed(4)}</td>
              <td className="num">
                {r.limits === null
                  ? '—'
                  : `${r.limits.min.toFixed(4)} – ${r.limits.max.toFixed(4)}`}
              </td>
              <td className="num">{r.total.toFixed(4)}</td>
              <td>{r.status}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
