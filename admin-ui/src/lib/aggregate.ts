// Pure aggregation helpers for the Market view (Milestone 4).
//
// `energy_rate` is a price per kWh, on orders and on trades. A trade's rate is its
// bid's rate (pay-as-bid), so its value is `energy_rate × selected_energy`.

import type { DbOrderComponent, TradeSchema } from '../api/schema';

/** Total price of an order: its per-kWh rate times its energy. */
export function orderTotal(c: DbOrderComponent): number {
  return c.energy_rate * c.energy;
}

/** Value of a trade: its per-kWh rate times the traded energy. */
export function tradeTotal(trade: TradeSchema): number {
  return trade.parameters.energy_rate * trade.parameters.selected_energy;
}

export interface SlotAgg {
  time_slot: number;
  trade_count: number;
  /** Sum of selected_energy across the slot's trades (kWh). */
  volume: number;
  /** selected_energy-weighted mean per-kWh rate; null if no valid trades. */
  avgRatePerKwh: number | null;
  /** Trade with the maximum creation_time in the slot. */
  latestTrade: TradeSchema;
}

/**
 * Reduce trades into one aggregate per distinct `time_slot`, sorted ascending.
 *
 * - volume         = Σ selected_energy
 * - avgRatePerKwh  = Σ(rate_i · selected_energy_i) / Σ(selected_energy_i);
 *                    null if the slot traded no energy.
 * - latestTrade    = trade with max creation_time
 * - trade_count    = number of trades in the slot
 */
export function perSlotAggregates(trades: TradeSchema[]): SlotAgg[] {
  const bySlot = new Map<number, TradeSchema[]>();
  for (const t of trades) {
    const bucket = bySlot.get(t.time_slot);
    if (bucket) bucket.push(t);
    else bySlot.set(t.time_slot, [t]);
  }

  const out: SlotAgg[] = [];
  for (const [time_slot, slotTrades] of bySlot) {
    let volume = 0;
    let value = 0;
    let latestTrade = slotTrades[0];

    for (const t of slotTrades) {
      const energy = t.parameters.selected_energy;
      volume += energy;

      value += tradeTotal(t);

      if (t.creation_time > latestTrade.creation_time) latestTrade = t;
    }

    out.push({
      time_slot,
      trade_count: slotTrades.length,
      volume,
      avgRatePerKwh: volume > 0 ? value / volume : null,
      latestTrade,
    });
  }

  return out.sort((a, b) => a.time_slot - b.time_slot);
}
