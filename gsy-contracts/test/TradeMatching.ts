import { loadFixture, time } from "@nomicfoundation/hardhat-toolbox/network-helpers";
import { expect } from "chai";
import { ethers } from "hardhat";
import {
  bytes16Id,
  createOpenMarket,
  deployUpgradeableContract,
  ENERGY_TYPE_GREEN,
  ENERGY_TYPE_NONE,
  MATCHING_ALGORITHM_PAY_AS_CLEAR,
  OPEN_MARKET_DURATION,
  ORDER_TYPE_BID,
  ORDER_TYPE_ASK,
  ZERO_BYTES16,
} from "./utils";

describe("TradeMatching", function () {
  // Clearing status enum values (adjust if your contract defines them differently)
  const CLEARING_STATUS_FINAL = 1;
  const ORDER_STATUS_PARTIALLY_FILLED = 5;
  const ORDER_STATUS_FILLED = 6;

  async function deployMatchingFixture() {
    const [admin, buyer, seller, operator, executionEngine] =
        await ethers.getSigners();

    const controller = await deployUpgradeableContract("MarketController", [
      admin.address,
    ]);
    const registry = await deployUpgradeableContract("OrderRegistry", [
      admin.address,
      await controller.getAddress(),
    ]);
    const tradeMatching = await deployUpgradeableContract("TradeMatching", [
      admin.address,
      await registry.getAddress(),
    ]);

    const ORCHESTRATOR_ROLE = await controller.ORCHESTRATOR_ROLE();
    await controller.grantRole(ORCHESTRATOR_ROLE, admin.address);

    const MATCHING_ROLE_REGISTRY = await registry.MATCHING_ROLE();
    await registry.grantRole(
        MATCHING_ROLE_REGISTRY,
        await tradeMatching.getAddress(),
    );

    const OPERATOR_ROLE = await tradeMatching.OPERATOR_ROLE();
    await tradeMatching.grantRole(OPERATOR_ROLE, operator.address);
    const EXECUTION_ENGINE_ROLE = await tradeMatching.EXECUTION_ENGINE_ROLE();
    await tradeMatching.grantRole(EXECUTION_ENGINE_ROLE, executionEngine.address);

    const buyerActorId = bytes16Id("actor:buyer");
    const sellerActorId = bytes16Id("actor:seller");
    const marketId = bytes16Id("market-1");
    const market = await createOpenMarket(controller, marketId);
    // A second, pay-as-clear market for the uniform pricing checks.
    const pacMarketId = bytes16Id("market-pac");
    await createOpenMarket(controller, pacMarketId, {
      communityId: bytes16Id("community-pac"),
      deliveryStartTime: market.deliveryStartTime,
      deliveryEndTime: market.deliveryEndTime,
      matchingAlgorithm: MATCHING_ALGORITHM_PAY_AS_CLEAR,
    });

    // These fixture signers act as submission services; participant IDs remain independent.
    await registry.grantRole(await registry.COMMUNITY_CLIENT_ROLE(), buyer.address);
    await registry.grantRole(await registry.COMMUNITY_CLIENT_ROLE(), seller.address);

    const bid = {
      orderId: bytes16Id("bid-1"),
      createdBy: buyerActorId,
      marketId: marketId,
      timeSlot: market.deliveryStartTime,
      creationTime: 900,
      energy: 100,
      energyRate: 50,
      energySourceMask: ENERGY_TYPE_GREEN,
      energyType: ENERGY_TYPE_NONE,
      isBid: ORDER_TYPE_BID,
      preferredTradingPartners: [sellerActorId],
      preferredEnergyRate: 45,
    };

    const offer = {
      orderId: bytes16Id("offer-1"),
      createdBy: sellerActorId,
      marketId: marketId,
      timeSlot: market.deliveryStartTime,
      creationTime: 900,
      energy: 100,
      energyRate: 40,
      energySourceMask: ENERGY_TYPE_NONE,
      energyType: ENERGY_TYPE_GREEN,
      isBid: ORDER_TYPE_ASK,
      preferredTradingPartners: [] as string[],
      preferredEnergyRate: 0,
    };

    // Helper to build a ClearingResult, defaulting tradedQuantity to the
    // sum of the provided matches' selectedEnergy.
    const makeClearingResult = (overrides = {}) => ({
      marketId,
      clearingStatus: CLEARING_STATUS_FINAL,
      clearingPrice: 45,
      totalSupply: 100,
      totalDemand: 100,
      tradedQuantity: 100,
      numTrades: 1,
      ...overrides,
    });

    // Second, preference-free order pair so a batch can hold two Standard matches.
    const bid2 = {
      ...bid,
      orderId: bytes16Id("bid-2"),
      energySourceMask: ENERGY_TYPE_NONE,
      preferredTradingPartners: [] as string[],
      preferredEnergyRate: 0,
    };
    const offer2 = { ...offer, orderId: bytes16Id("offer-2") };
    const standardMatch = (tradeId: string, b: any, o: any, clearingPrice: number) => ({
      tradeId: bytes16Id(tradeId),
      bid: b,
      offer: o,
      residualBidId: ZERO_BYTES16,
      residualOfferId: ZERO_BYTES16,
      selectedEnergy: 100,
      clearingPrice,
      matchType: 0,
    });

    return {
      controller,
      tradeMatching,
      registry,
      buyer,
      seller,
      operator,
      executionEngine,
      bid,
      offer,
      buyerActorId,
      sellerActorId,
      marketId,
      pacMarketId,
      makeClearingResult,
      bid2,
      offer2,
      standardMatch,
      admin,
    };
  }

  it("Should expose the match type in submitMatches calldata", async function () {
    const factory = await ethers.getContractFactory("TradeMatching");
    const fields = factory.interface.getFunction("submitMatches")!
      .inputs[0].arrayChildren!.components![0].arrayChildren!.components!;
    expect(fields.map((field) => field.name)).to.deep.equal([
      "tradeId", "bid", "offer", "residualBidId", "residualOfferId",
      "selectedEnergy", "clearingPrice", "matchType",
    ]);
    expect(fields[7].type).to.equal("uint8");
  });

  for (const [bidPartner, offerPartner, eligible] of [
    ["none", "none", false],
    ["counterparty", "none", true],
    ["none", "counterparty", true],
    ["counterparty", "counterparty", true],
    ["other", "none", false],
    ["none", "other", false],
    ["counterparty", "other", false],
    ["other", "counterparty", false],
    ["order-id", "counterparty", false],
    ["counterparty", "order-id", false],
  ] as const) {
    it(`Should validate preferred counterparties: ${bidPartner}/${offerPartner}`, async function () {
      const { tradeMatching, registry, buyer, seller, operator, bid: originalBid, offer: originalOffer } =
        await loadFixture(deployMatchingFixture);
      const bid = { ...originalBid, energySourceMask: 0 };
      const offer = { ...originalOffer };
      const partner = (kind: string, counterparty: typeof bid) =>
        kind === "none" ? [] : [kind === "counterparty" ? counterparty.createdBy
          : kind === "order-id" ? counterparty.orderId
          : bytes16Id("unavailable-partner")];
      bid.preferredTradingPartners = partner(bidPartner, offer);
      offer.preferredTradingPartners = partner(offerPartner, bid);
      bid.preferredEnergyRate = offer.preferredEnergyRate = 45;
      await registry.connect(buyer).placeOrder(bid);
      await registry.connect(seller).placeOrder(offer);
      const matchData = {
        tradeId: bytes16Id("partner-validation"),
        bid, offer,
        residualBidId: ZERO_BYTES16, residualOfferId: ZERO_BYTES16,
        selectedEnergy: 100, clearingPrice: 45, matchType: 1,
      };
      if (eligible) {
        await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([matchData])))
          .to.emit(tradeMatching, "TradeMatched");
      } else {
        await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([matchData])))
          .to.be.revertedWithCustomError(tradeMatching, "InvalidPreferences");
        expect(await registry.getStatus(bid.orderId)).to.equal(1);
        expect(await registry.getStatus(offer.orderId)).to.equal(1);
        // Preferences are not exclusive restrictions on standard matching.
        await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([{ ...matchData, matchType: 0 }])))
          .to.emit(tradeMatching, "TradeMatched");
      }
    });
  }

  for (const [partnerFilter, source, eligible] of [
    ["includes", 3, true], ["none", 2, true], ["includes", 6, true], ["includes", 1, false],
    ["excludes", 3, false], ["none", 0, false],
  ] as const) {
    it('Should combine the buyer source mask with the partner set: ' + partnerFilter + '/' + source, async function () {
      const { tradeMatching, registry, buyer, seller, operator, bid, offer, standardMatch } = await loadFixture(deployMatchingFixture);
      const other = bytes16Id("other-owner");
      const partners = partnerFilter === "none" ? [] : partnerFilter === "includes" ? [other, offer.createdBy].sort() : [other];
      const b = { ...bid, preferredTradingPartners: partners, energySourceMask: 2 | 4 | 32 }; // PV, hydro or grey
      const o = { ...offer, energyType: source };
      await registry.connect(buyer).placeOrder(b);
      await registry.connect(seller).placeOrder(o);
      const result = tradeMatching.connect(operator).submitMatches(asMarketBatch([{
        ...standardMatch("source-validation", b, o, 45), matchType: 1,
      }]));
      if (eligible) await expect(result).to.emit(tradeMatching, "TradeMatched");
      else await expect(result).to.be.revertedWithCustomError(tradeMatching, "InvalidPreferences");
    });
  }

  for (const [name, bidRate, offerRate, bidPreferred, offerPreferred, price, valid] of [
    ["equal preferred rates", 50, 40, 45, 45, 45, true],
    ["absent offer preferred rate", 50, 45, 45, 0, 45, true],
    ["absent bid preferred rate", 45, 40, 0, 45, 45, true],
    ["both preferred rates absent", 45, 45, 0, 0, 45, true],
    ["below normal offer limit", 50, 40, 30, 30, 30, true],
    ["above normal bid limit", 50, 40, 60, 60, 60, true],
    ["unequal preferred rates at bid quote", 50, 40, 45, 42, 45, true],
    ["unequal preferred rates at offer quote", 50, 40, 45, 42, 42, true],
    ["unequal preferred rates at interior price", 50, 40, 45, 42, 43, true],
    ["unequal fallback rates", 50, 40, 0, 0, 50, true],
    ["unequal offer fallback rate", 50, 40, 45, 0, 45, true],
    ["unequal bid fallback rate", 50, 40, 0, 45, 50, true],
    ["crossed normal limits with compatible preferred rates", 35, 55, 50, 40, 50, true],
    ["below preferred offer limit", 50, 40, 45, 42, 41, false],
    ["above preferred bid limit", 50, 40, 45, 42, 46, false],
    ["incompatible preferred rates", 50, 40, 42, 45, 43, false],
    ["incorrect match price", 50, 40, 45, 45, 44, false],
  ] as const) {
    it(`Should validate preferred prices: ${name}`, async function () {
      const { tradeMatching, registry, buyer, seller, operator, bid: originalBid, offer: originalOffer } =
        await loadFixture(deployMatchingFixture);
      const bid = { ...originalBid };
      const offer = { ...originalOffer };
      bid.energyRate = bidRate;
      offer.energyRate = offerRate;
      bid.preferredEnergyRate = bidPreferred;
      offer.preferredEnergyRate = offerPreferred;
      offer.preferredTradingPartners = [bid.createdBy];
      await registry.connect(buyer).placeOrder(bid);
      await registry.connect(seller).placeOrder(offer);
      const matchData = {
        tradeId: bytes16Id("price-validation"),
        bid, offer,
        residualBidId: ZERO_BYTES16, residualOfferId: ZERO_BYTES16,
        selectedEnergy: 100, clearingPrice: price, matchType: 1,
      };
      if (price < offerRate || price > bidRate) {
        await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([{ ...matchData, matchType: 0 }])))
          .to.be.revertedWithCustomError(tradeMatching, "PriceMismatch");
      }
      if (valid) {
        await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([matchData])))
          .to.emit(tradeMatching, "TradeMatched");
      } else {
        await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([matchData])))
          .to.be.revertedWithCustomError(tradeMatching, "PriceMismatch");
        expect(await registry.getStatus(bid.orderId)).to.equal(1);
        expect(await registry.getStatus(offer.orderId)).to.equal(1);
        await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([{ ...matchData, matchType: 0 }])))
          .to.emit(tradeMatching, "TradeMatched");
      }
    });
  }

  for (const matchType of [0, 1]) {
    it(`Should reject self-trades for match type ${matchType}`, async function () {
      const { tradeMatching, registry, buyer, operator, bid: originalBid, offer: originalOffer } =
        await loadFixture(deployMatchingFixture);
      const bid = { ...originalBid, preferredTradingPartners: [originalBid.createdBy] };
      const offer = {
        ...originalOffer,
        createdBy: bid.createdBy,
        preferredTradingPartners: [bid.createdBy],
        preferredEnergyRate: bid.preferredEnergyRate,
      };
      await registry.connect(buyer).placeOrder(bid);
      await registry.connect(buyer).placeOrder(offer);
      await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([{
        tradeId: bytes16Id("self-trade"), bid, offer,
        residualBidId: ZERO_BYTES16, residualOfferId: ZERO_BYTES16,
        selectedEnergy: 100, clearingPrice: 45, matchType,
      }]))).to.be.revertedWithCustomError(tradeMatching, "InvalidOrderParams");
      expect(await registry.getStatus(bid.orderId)).to.equal(1);
      expect(await registry.getStatus(offer.orderId)).to.equal(1);
    });
  }

  it("Should reject an unknown match type", async function () {
    const { tradeMatching, registry, buyer, seller, operator, bid, offer } =
      await loadFixture(deployMatchingFixture);
    await registry.connect(buyer).placeOrder(bid);
    await registry.connect(seller).placeOrder(offer);
    await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([{
      tradeId: bytes16Id("invalid-match-type"), bid, offer,
      residualBidId: ZERO_BYTES16, residualOfferId: ZERO_BYTES16,
      selectedEnergy: 100, clearingPrice: 45, matchType: 2,
    }]))).to.be.reverted;
    expect(await registry.getStatus(bid.orderId)).to.equal(1);
    expect(await registry.getStatus(offer.orderId)).to.equal(1);
  });

  it("Should record a valid match", async function () {
    const {
      tradeMatching,
      registry,
      buyer,
      seller,
      operator,
      bid,
      offer,
      buyerActorId,
      sellerActorId,
      marketId,
      makeClearingResult,
    } = await loadFixture(deployMatchingFixture);

    await registry.connect(buyer).placeOrder(bid);
    await registry.connect(seller).placeOrder(offer);

    const matchData = {
      tradeId: bytes16Id("trade-1"),
      bid,
      offer,
      residualBidId: ZERO_BYTES16,
      residualOfferId: ZERO_BYTES16,
      selectedEnergy: 100,
      clearingPrice: 45,
      matchType: 0,
    };

    const matchBatch = {
      matches: [matchData],
      clearingResult: makeClearingResult(),
    };

    const tx = tradeMatching.connect(operator).submitMatches([matchBatch]);
    await expect(tx)
        .to.emit(tradeMatching, "TradeMatched")
        .withArgs(
            matchData.tradeId,
            bid.orderId,
            offer.orderId,
            buyerActorId,
            sellerActorId,
            marketId,
            bid.timeSlot,
            ZERO_BYTES16,
            ZERO_BYTES16,
            matchData.selectedEnergy,
            matchData.clearingPrice,
        );

    for (const order of [bid, offer]) {
      await expect(tx).to.emit(registry, "OrderStatusUpdated")
        .withArgs(order.orderId, ORDER_STATUS_FILLED);
      expect(await registry.getStatus(order.orderId)).to.equal(ORDER_STATUS_FILLED);
    }
  });

  it("Should reject matches after market closure, including after attempted recreation", async function () {
    const { tradeMatching, registry, controller, buyer, seller, operator, bid, offer, marketId } =
      await loadFixture(deployMatchingFixture);
    await registry.connect(buyer).placeOrder(bid);
    await registry.connect(seller).placeOrder(offer);
    const matchData = {
      tradeId: bytes16Id("expired-trade"), bid, offer,
      residualBidId: ZERO_BYTES16, residualOfferId: ZERO_BYTES16,
      selectedEnergy: 100, clearingPrice: 45, matchType: 0,
    };
    await time.increase(OPEN_MARKET_DURATION);
    await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([matchData])))
      .to.be.revertedWithCustomError(tradeMatching, "OrderNotOpen");
    await expect(createOpenMarket(controller, marketId))
      .to.be.revertedWithCustomError(controller, "InvalidMarket")
      .withArgs(marketId);
    await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([matchData])))
      .to.be.revertedWithCustomError(tradeMatching, "OrderNotOpen");
  });

  it("Should emit a MarketClearing event", async function () {
    const {
      tradeMatching,
      registry,
      buyer,
      seller,
      operator,
      bid,
      offer,
      marketId,
      makeClearingResult,
    } = await loadFixture(deployMatchingFixture);

    await registry.connect(buyer).placeOrder(bid);
    await registry.connect(seller).placeOrder(offer);

    const matchData = {
      tradeId: bytes16Id("trade-1"),
      bid,
      offer,
      residualBidId: ZERO_BYTES16,
      residualOfferId: ZERO_BYTES16,
      selectedEnergy: 100,
      clearingPrice: 45,
      matchType: 0,
    };

    const clearingResult = makeClearingResult();
    const matchBatch = { matches: [matchData], clearingResult };

    await expect(tradeMatching.connect(operator).submitMatches([matchBatch]))
        .to.emit(tradeMatching, "MarketClearing")
        .withArgs(
            clearingResult.marketId,
            clearingResult.clearingStatus,
            clearingResult.clearingPrice,
            clearingResult.totalSupply,
            clearingResult.totalDemand,
            clearingResult.tradedQuantity,
            clearingResult.numTrades,
        );
  });

  it("Should revert when tradedQuantity does not match summed selectedEnergy", async function () {
    const {
      tradeMatching,
      registry,
      buyer,
      seller,
      operator,
      bid,
      offer,
      makeClearingResult,
    } = await loadFixture(deployMatchingFixture);

    await registry.connect(buyer).placeOrder(bid);
    await registry.connect(seller).placeOrder(offer);

    const matchData = {
      tradeId: bytes16Id("trade-1"),
      bid,
      offer,
      residualBidId: ZERO_BYTES16,
      residualOfferId: ZERO_BYTES16,
      selectedEnergy: 100,
      clearingPrice: 45,
      matchType: 0,
    };

    const matchBatch = {
      matches: [matchData],
      clearingResult: makeClearingResult({ tradedQuantity: 99 }),
    };

    await expect(
        tradeMatching.connect(operator).submitMatches([matchBatch]),
    ).to.be.revertedWithCustomError(tradeMatching, "TradedQuantityMismatch");
  });

  it("Should emit residual order ids for partially filled orders", async function () {
    const {
      tradeMatching,
      registry,
      buyer,
      seller,
      operator,
      bid,
      offer,
      buyerActorId,
      sellerActorId,
      marketId,
      makeClearingResult,
    } = await loadFixture(deployMatchingFixture);

    const partialOffer = { ...offer, energy: 150 };
    const residualOfferId = bytes16Id("residual-offer-1");

    await registry.connect(buyer).placeOrder(bid);
    await registry.connect(seller).placeOrder(partialOffer);

    const matchData = {
      tradeId: bytes16Id("trade-partial-1"),
      bid,
      offer: partialOffer,
      residualBidId: ZERO_BYTES16,
      residualOfferId,
      selectedEnergy: 100,
      clearingPrice: 45,
      matchType: 0,
    };

    const matchBatch = {
      matches: [matchData],
      clearingResult: makeClearingResult(),
    };

    await expect(tradeMatching.connect(operator).submitMatches([matchBatch]))
        .to.emit(tradeMatching, "TradeMatched")
        .withArgs(
            matchData.tradeId,
            bid.orderId,
            partialOffer.orderId,
            buyerActorId,
            sellerActorId,
            marketId,
            bid.timeSlot,
            ZERO_BYTES16,
            residualOfferId,
            matchData.selectedEnergy,
            matchData.clearingPrice,
        );
  });

  // Preserve the market-level accounting expected by the current matching ABI.
  function asMarketBatch(matches: any[]) {
    return [{
      matches,
      clearingResult: {
        marketId: matches[0].bid.marketId,
        clearingStatus: CLEARING_STATUS_FINAL,
        clearingPrice: matches[0].clearingPrice,
        totalSupply: 0,
        totalDemand: 0,
        tradedQuantity: matches.reduce((total, match) => total + match.selectedEnergy, 0),
        numTrades: matches.length,
      },
    }];
  }

  for (const side of ["bid", "offer"] as const) {
    for (const sameBatch of [true, false]) {
      it(`Should register and match a residual ${side} in ${sameBatch ? "the same batch" : "a later transaction"}`, async function () {
        const { tradeMatching, registry, buyer, seller, operator, bid, offer } =
          await loadFixture(deployMatchingFixture);
        const orders = { bid, offer };
        orders[side] = {
          ...orders[side], energy: 150, energySourceMask: 2 | 4,
          preferredTradingPartners: [bytes16Id("first-owner"), bytes16Id("second-owner")].sort(),
        };
        const otherSide = side === "bid" ? "offer" : "bid";
        const counterpart = {
          ...orders[otherSide],
          orderId: bytes16Id("second-counterpart"),
          energy: 50,
        };
        const residual = {
          ...orders[side],
          orderId: bytes16Id("residual"),
          energy: 50,
        };
        await registry.connect(buyer).placeOrder(orders.bid);
        await registry.connect(seller).placeOrder(orders.offer);
        await registry.connect(side === "bid" ? seller : buyer).placeOrder(counterpart);

        const first = {
          tradeId: bytes16Id("first-trade"),
          ...orders,
          residualBidId: side === "bid" ? residual.orderId : ZERO_BYTES16,
          residualOfferId: side === "offer" ? residual.orderId : ZERO_BYTES16,
          selectedEnergy: 100,
          clearingPrice: 45,
          matchType: 0,
        };
        const second = {
          ...first,
          tradeId: bytes16Id("second-trade"),
          [side]: residual,
          [otherSide]: counterpart,
          selectedEnergy: 50,
          residualBidId: ZERO_BYTES16,
          residualOfferId: ZERO_BYTES16,
        };

        const firstTx = tradeMatching.connect(operator).submitMatches(asMarketBatch(sameBatch ? [first, second] : [first]));
        await expect(firstTx).to.emit(registry, "OrderStatusUpdated")
          .withArgs(orders[side].orderId, ORDER_STATUS_PARTIALLY_FILLED);
        await expect(firstTx).to.emit(registry, "OrderStatusUpdated")
          .withArgs(orders[otherSide].orderId, ORDER_STATUS_FILLED);
        await expect(firstTx).to.emit(registry, "OrderPlaced").withArgs(
          residual.orderId, residual.createdBy, residual.marketId, residual.timeSlot,
          residual.creationTime, residual.energy, residual.energyRate,
          residual.energySourceMask, residual.energyType, residual.isBid,
          residual.preferredTradingPartners, residual.preferredEnergyRate,
        );
        const stored = await registry.getOrder(residual.orderId);
        for (const [field, value] of Object.entries(residual)) {
          if (Array.isArray(value)) expect(stored[field], field).to.deep.equal(value);
          else expect(stored[field], field).to.equal(value);
        }
        expect(await registry.getStatus(orders[side].orderId)).to.equal(ORDER_STATUS_PARTIALLY_FILLED);
        expect(await registry.getStatus(orders[otherSide].orderId)).to.equal(ORDER_STATUS_FILLED);
        if (!sameBatch) {
          expect(await registry.getStatus(residual.orderId)).to.equal(1);
          await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([second])))
            .to.emit(registry, "OrderStatusUpdated")
            .withArgs(residual.orderId, ORDER_STATUS_FILLED);
        }
        expect(await registry.getStatus(residual.orderId)).to.equal(ORDER_STATUS_FILLED);
        expect(await registry.getStatus(counterpart.orderId)).to.equal(ORDER_STATUS_FILLED);
        expect(await registry.getStatus(orders[side].orderId)).to.equal(ORDER_STATUS_PARTIALLY_FILLED);
        await expect(registry.connect(side === "bid" ? buyer : seller).cancelOrder(orders[side]))
          .to.be.revertedWithCustomError(registry, "OrderNotOpen");
        await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([first])))
          .to.be.revertedWithCustomError(tradeMatching, "OrderNotOpen");
        await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([second])))
          .to.be.revertedWithCustomError(tradeMatching, "OrderNotOpen");
      });
    }
  }

  it("Should mark both originals partially filled and keep their residuals open", async function () {
    const { tradeMatching, registry, buyer, seller, operator, bid, offer } =
      await loadFixture(deployMatchingFixture);
    await registry.connect(buyer).placeOrder(bid);
    await registry.connect(seller).placeOrder(offer);
    const residualBidId = bytes16Id("residual-bid");
    const residualOfferId = bytes16Id("residual-offer");
    const matchData = {
      tradeId: bytes16Id("partial-trade"),
      bid,
      offer,
      residualBidId,
      residualOfferId,
      selectedEnergy: 50,
      clearingPrice: 45,
      matchType: 0,
    };
    const tx = tradeMatching.connect(operator).submitMatches(asMarketBatch([matchData]));
    for (const [order, residualId] of [[bid, residualBidId], [offer, residualOfferId]] as const) {
      await expect(tx).to.emit(registry, "OrderStatusUpdated")
        .withArgs(order.orderId, ORDER_STATUS_PARTIALLY_FILLED);
      expect(await registry.getStatus(order.orderId)).to.equal(ORDER_STATUS_PARTIALLY_FILLED);
      expect(await registry.getStatus(residualId)).to.equal(1); // Open
      expect((await registry.getOrder(residualId)).energy).to.equal(50);
    }
  });

  for (const invalid of ["missing", "unexpected", "parent", "counterpart", "duplicate", "zero-energy", "excess-energy"]) {
    it(`Should reject ${invalid} residual match atomically`, async function () {
      const { tradeMatching, registry, buyer, seller, operator, bid, offer } =
        await loadFixture(deployMatchingFixture);
      await registry.connect(buyer).placeOrder(bid);
      await registry.connect(seller).placeOrder(offer);
      const residualBidId = bytes16Id("residual-bid");
      const matchData = {
        tradeId: bytes16Id("invalid-trade"),
        bid,
        offer,
        residualBidId,
        residualOfferId: bytes16Id("residual-offer"),
        selectedEnergy: 50,
        clearingPrice: 45,
        matchType: 0,
      };
      if (invalid === "missing") matchData.residualOfferId = ZERO_BYTES16;
      if (invalid === "unexpected") matchData.selectedEnergy = 100;
      if (invalid === "parent") matchData.residualOfferId = offer.orderId;
      if (invalid === "counterpart") matchData.residualOfferId = bid.orderId;
      if (invalid === "duplicate") matchData.residualOfferId = residualBidId;
      if (invalid === "zero-energy") matchData.selectedEnergy = 0;
      if (invalid === "excess-energy") matchData.selectedEnergy = 101;

      const errorContract = invalid.endsWith("energy") ? tradeMatching : registry;
      const errorName = invalid.endsWith("energy") ? "EnergyMismatch"
        : ["parent", "counterpart", "duplicate"].includes(invalid) ? "OrderAlreadyExists"
        : "InvalidOrderParams";
      await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([matchData])))
        .to.be.revertedWithCustomError(errorContract, errorName);
      expect(await registry.getStatus(bid.orderId)).to.equal(1);
      expect(await registry.getStatus(offer.orderId)).to.equal(1);
      expect(await registry.getStatus(residualBidId)).to.equal(0);
    });
  }

  it("Should restrict residual creation to the matching role", async function () {
    const { registry, buyer, bid } = await loadFixture(deployMatchingFixture);
    await registry.connect(buyer).placeOrder(bid);
    await expect(registry.connect(buyer).fillOrder(bid.orderId, 50, bytes16Id("residual")))
      .to.be.revertedWithCustomError(registry, "AccessControlUnauthorizedAccount");
  });

  async function matchedVerificationFixture() {
    const fixture = await deployMatchingFixture();
    const { registry, buyer, seller, operator, tradeMatching, bid, offer } = fixture;
    await registry.connect(buyer).placeOrder(bid);
    await registry.connect(seller).placeOrder(offer);
    const matchData = {
      tradeId: bytes16Id("verification-trade"), bid, offer,
      residualBidId: bytes16Id("verification-residual-bid"),
      residualOfferId: bytes16Id("verification-residual-offer"),
      selectedEnergy: 50, clearingPrice: 45, matchType: 0,
    };
    await tradeMatching.connect(operator).submitMatches(asMarketBatch([matchData]));
    return { ...fixture, matchData };
  }

  for (const matchType of [0, 1]) {
    it(`Should complete fully filled orders of match type ${matchType} without a penalty transaction`, async function () {
      const { tradeMatching, registry, buyer, seller, operator, executionEngine, bid, offer } = await loadFixture(deployMatchingFixture);
      await registry.connect(buyer).placeOrder(bid);
      await registry.connect(seller).placeOrder(offer);
      const tradeId = bytes16Id("fully-delivered");
      await tradeMatching.connect(operator).submitMatches(asMarketBatch([{
        tradeId, bid, offer, residualBidId: ZERO_BYTES16, residualOfferId: ZERO_BYTES16,
        selectedEnergy: 100, clearingPrice: 45, matchType,
      }]));
      const tx = tradeMatching.connect(executionEngine).completeDeliveryVerification([{
        tradeId, buyerPenaltyEnergy: 0, sellerPenaltyEnergy: 0,
      }]);
      await expect(tx).to.emit(tradeMatching, "DeliveryVerified");
      await expect(tx).not.to.emit(tradeMatching, "PenaltyRecorded");
      for (const order of [bid, offer]) {
        expect(await registry.getStatus(order.orderId)).to.equal(2);
      }
    });
  }

  for (const [buyerPenaltyEnergy, sellerPenaltyEnergy] of [[0, 0], [30, 0], [0, 20], [30, 20]]) {
    it(`Should atomically verify delivery with penalties ${buyerPenaltyEnergy}/${sellerPenaltyEnergy}, without completing residuals`, async function () {
      const { tradeMatching, registry, controller, executionEngine, marketId, matchData, buyerActorId, sellerActorId } =
        await loadFixture(matchedVerificationFixture);
      // Completion remains valid after the market closes and its residuals expire.
      await time.increase(OPEN_MARKET_DURATION);
      const verdict = { tradeId: matchData.tradeId, buyerPenaltyEnergy, sellerPenaltyEnergy };
      const tx = tradeMatching.connect(executionEngine).completeDeliveryVerification([verdict, verdict]);
      await expect(tx).to.emit(tradeMatching, "DeliveryVerified")
        .withArgs(matchData.tradeId, matchData.bid.orderId, matchData.offer.orderId);
      const receipt = await (await tx).wait();
      const events = receipt.logs.filter((log: any) => {
        try { return tradeMatching.interface.parseLog(log)?.name === "DeliveryVerified"; }
        catch { return false; }
      });
      expect(events).to.have.length(1);
      for (const order of [matchData.bid, matchData.offer]) {
        expect(await registry.getStatus(order.orderId)).to.equal(2); // Executed
      }
      for (const residualId of [matchData.residualBidId, matchData.residualOfferId]) {
        expect(await registry.getStatus(residualId)).to.equal(4); // Expired, not Executed
      }
      expect((await tradeMatching.matchedTrades(matchData.tradeId)).verified).to.equal(true);
      expect(await tradeMatching.penaltyEnergyByTrade(matchData.tradeId)).to.equal(buyerPenaltyEnergy + sellerPenaltyEnergy);
      expect(await tradeMatching.penaltyEnergyByActor(buyerActorId)).to.equal(buyerPenaltyEnergy);
      expect(await tradeMatching.penaltyEnergyByActor(sellerActorId)).to.equal(sellerPenaltyEnergy);
      await expect(tradeMatching.connect(executionEngine).completeDeliveryVerification([verdict]))
        .not.to.emit(tradeMatching, "DeliveryVerified");
      expect(await tradeMatching.penaltyEnergyByTrade(matchData.tradeId)).to.equal(buyerPenaltyEnergy + sellerPenaltyEnergy);
      await expect(tradeMatching.connect(executionEngine).submitPenalties([{
        tradeId: matchData.tradeId, marketId, penalizedActorId: buyerActorId, penaltyEnergy: 1,
      }])).to.be.revertedWithCustomError(tradeMatching, "InvalidPenalty");
    });
  }

  it("Should sum buyer and seller penalties beyond uint64 without overflowing", async function () {
    const { tradeMatching, executionEngine, matchData } = await loadFixture(matchedVerificationFixture);
    const buyerPenaltyEnergy = (1n << 64n) - 1n;
    const sellerPenaltyEnergy = 1n;
    await tradeMatching.connect(executionEngine).completeDeliveryVerification([{
      tradeId: matchData.tradeId, buyerPenaltyEnergy, sellerPenaltyEnergy,
    }]);
    expect(await tradeMatching.penaltyEnergyByTrade(matchData.tradeId))
      .to.equal(buyerPenaltyEnergy + sellerPenaltyEnergy);
    expect((await tradeMatching.matchedTrades(matchData.tradeId)).verified).to.equal(true);
  });

  it("Should restrict verification to the execution role and reject unknown trades atomically", async function () {
    const { tradeMatching, registry, operator, executionEngine, matchData } = await loadFixture(matchedVerificationFixture);
    const verdict = { tradeId: matchData.tradeId, buyerPenaltyEnergy: 10, sellerPenaltyEnergy: 0 };
    await expect(tradeMatching.connect(operator).completeDeliveryVerification([verdict]))
      .to.be.revertedWithCustomError(tradeMatching, "AccessControlUnauthorizedAccount");
    await expect(tradeMatching.connect(executionEngine).completeDeliveryVerification([
      verdict, { ...verdict, tradeId: bytes16Id("unknown") },
    ])).to.be.revertedWithCustomError(tradeMatching, "UnknownTrade");
    expect(await tradeMatching.penaltyEnergyByTrade(matchData.tradeId)).to.equal(0);
    expect((await tradeMatching.matchedTrades(matchData.tradeId)).verified).to.equal(false);
    expect(await registry.getStatus(matchData.bid.orderId)).to.equal(ORDER_STATUS_PARTIALLY_FILLED);
  });

  it("Should reject self-trades without allowing delivery verification", async function () {
    const { tradeMatching, registry, buyer, operator, executionEngine, bid, offer } = await loadFixture(deployMatchingFixture);
    const sameActorOffer = { ...offer, createdBy: bid.createdBy };
    await registry.connect(buyer).placeOrder(bid);
    await registry.connect(buyer).placeOrder(sameActorOffer);
    const tradeId = bytes16Id("same-actor-trade");
    await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([{
      tradeId, bid, offer: sameActorOffer, residualBidId: ZERO_BYTES16, residualOfferId: ZERO_BYTES16,
      selectedEnergy: 100, clearingPrice: 45, matchType: 0,
    }]))).to.be.revertedWithCustomError(tradeMatching, "InvalidOrderParams");
    await expect(tradeMatching.connect(executionEngine).completeDeliveryVerification([{
      tradeId, buyerPenaltyEnergy: 10, sellerPenaltyEnergy: 0,
    }])).to.be.revertedWithCustomError(tradeMatching, "UnknownTrade");
    expect(await tradeMatching.penaltyEnergyByTrade(tradeId)).to.equal(0);
    expect(await tradeMatching.penaltyEnergyByActor(bid.createdBy)).to.equal(0);
  });

  it("Should reuse matching pre-recorded penalties but reject a conflicting verdict", async function () {
    const { tradeMatching, executionEngine, matchData, buyerActorId, marketId } = await loadFixture(matchedVerificationFixture);
    await tradeMatching.connect(executionEngine).submitPenalties([{
      tradeId: matchData.tradeId, marketId, penalizedActorId: buyerActorId, penaltyEnergy: 10,
    }]);
    await expect(tradeMatching.connect(executionEngine).completeDeliveryVerification([{
      tradeId: matchData.tradeId, buyerPenaltyEnergy: 20, sellerPenaltyEnergy: 0,
    }])).to.be.revertedWithCustomError(tradeMatching, "InvalidPenalty");
    await tradeMatching.connect(executionEngine).completeDeliveryVerification([{
      tradeId: matchData.tradeId, buyerPenaltyEnergy: 10, sellerPenaltyEnergy: 5,
    }]);
    expect(await tradeMatching.penaltyEnergyByTrade(matchData.tradeId)).to.equal(15);
    expect(await tradeMatching.penaltyEnergyByActor(buyerActorId)).to.equal(10);
  });

  it("Should reject reusing a trade ID for different consumed orders", async function () {
    const { tradeMatching, registry, operator, matchData } = await loadFixture(matchedVerificationFixture);
    const bid = { ...matchData.bid, orderId: matchData.residualBidId, energy: 50 };
    const offer = { ...matchData.offer, orderId: matchData.residualOfferId, energy: 50 };
    await expect(tradeMatching.connect(operator).submitMatches(asMarketBatch([{
      ...matchData, bid, offer, residualBidId: ZERO_BYTES16, residualOfferId: ZERO_BYTES16,
    }]))).to.be.revertedWithCustomError(tradeMatching, "TradeAlreadyMatched");
    expect(await registry.getStatus(bid.orderId)).to.equal(1);
  });

  it("Should not complete an open residual or allow an unauthorized completion", async function () {
    const { registry, buyer, matchData } = await loadFixture(matchedVerificationFixture);
    await expect(registry.connect(buyer).markExecuted(matchData.bid.orderId))
      .to.be.revertedWithCustomError(registry, "AccessControlUnauthorizedAccount");
    await registry.grantRole(await registry.MATCHING_ROLE(), buyer.address);
    await expect(registry.connect(buyer).markExecuted(matchData.residualBidId))
      .to.be.revertedWithCustomError(registry, "OrderNotFilled");
  });

  it("Should submit penalties from the execution engine", async function () {
    const { tradeMatching, buyerActorId, executionEngine, marketId } =
        await loadFixture(deployMatchingFixture);

    const tradeId1 = bytes16Id("trade-1");
    const tradeId2 = bytes16Id("trade-2");

    const penalties = [
      {
        penalizedActorId: buyerActorId,
        marketId,
        tradeId: tradeId1,
        penaltyEnergy: 30,
      },
      {
        penalizedActorId: buyerActorId,
        marketId,
        tradeId: tradeId2,
        penaltyEnergy: 70,
      },
    ];

    await expect(tradeMatching.connect(executionEngine).submitPenalties(penalties))
        .to.emit(tradeMatching, "PenaltyRecorded")
        .withArgs(buyerActorId, marketId, tradeId1, 30)
        .and.to.emit(tradeMatching, "PenaltiesSubmitted")
        .withArgs(2);

    expect(await tradeMatching.penaltyEnergyByTrade(tradeId1)).to.equal(30);
    expect(await tradeMatching.penaltyEnergyByTrade(tradeId2)).to.equal(70);
    expect(await tradeMatching.penaltyEnergyByActor(buyerActorId)).to.equal(100);
  });

  it("Should fail penalties submission from unauthorized account", async function () {
    const { tradeMatching, buyerActorId, operator, marketId } = await loadFixture(
        deployMatchingFixture,
    );

    const penalties = [
      {
        penalizedActorId: buyerActorId,
        marketId,
        tradeId: bytes16Id("trade-1"),
        penaltyEnergy: 10,
      },
    ];

    await expect(
        tradeMatching.connect(operator).submitPenalties(penalties),
    ).to.be.revertedWithCustomError(
        tradeMatching,
        "AccessControlUnauthorizedAccount",
    );
  });

  it("Should fail penalties submission with invalid payload", async function () {
    const { tradeMatching, executionEngine, marketId } = await loadFixture(
        deployMatchingFixture,
    );

    const penalties = [
      {
        penalizedActorId: ZERO_BYTES16,
        marketId,
        tradeId: bytes16Id("trade-1"),
        penaltyEnergy: 10,
      },
    ];

    await expect(
        tradeMatching.connect(executionEngine).submitPenalties(penalties),
    ).to.be.revertedWithCustomError(tradeMatching, "InvalidPenalty");
  });

  it("Should fail if orders are not open", async function () {
    const { tradeMatching, operator, bid, offer, makeClearingResult } =
        await loadFixture(deployMatchingFixture);

    const matchData = {
      tradeId: bytes16Id("trade-1"),
      bid,
      offer,
      residualBidId: ZERO_BYTES16,
      residualOfferId: ZERO_BYTES16,
      selectedEnergy: 100,
      clearingPrice: 45,
      matchType: 0,
    };

    const matchBatch = {
      matches: [matchData],
      clearingResult: makeClearingResult(),
    };

    await expect(
        tradeMatching.connect(operator).submitMatches([matchBatch]),
    ).to.be.revertedWithCustomError(tradeMatching, "OrderNotOpen");
  });

  it("Should fail if match order details do not match stored orders", async function () {
    const { tradeMatching, registry, buyer, seller, operator, bid, offer, makeClearingResult } =
        await loadFixture(deployMatchingFixture);

    await registry.connect(buyer).placeOrder(bid);
    await registry.connect(seller).placeOrder(offer);

    const tamperedBid = { ...bid, energyRate: bid.energyRate + 1 };
    const matchData = {
      tradeId: bytes16Id("trade-1"),
      bid: tamperedBid,
      offer,
      residualBidId: ZERO_BYTES16,
      residualOfferId: ZERO_BYTES16,
      selectedEnergy: 100,
      clearingPrice: 45,
      matchType: 0,
    };

    const matchBatch = {
      matches: [matchData],
      clearingResult: makeClearingResult(),
    };

    await expect(
        tradeMatching.connect(operator).submitMatches([matchBatch]),
    ).to.be.revertedWithCustomError(tradeMatching, "InvalidOrderParams");
  });

  for (const side of ["bid", "offer"] as const) {
    for (const field of [
      "isBid",
      "preferredTradingPartners",
      "preferredEnergyRate",
    ] as const) {
      it(`Should reject a changed ${field} on the ${side}`, async function () {
        const { tradeMatching, registry, buyer, seller, operator, bid, offer, makeClearingResult } =
          await loadFixture(deployMatchingFixture);

        await registry.connect(buyer).placeOrder(bid);
        await registry.connect(seller).placeOrder(offer);

        const order = side === "bid" ? bid : offer;
        const changedValue = field === "isBid"
          ? !order.isBid
          : field === "preferredEnergyRate"
            ? order.preferredEnergyRate + 1
            : [bytes16Id("different-partner")];
        const matchData = {
          tradeId: bytes16Id("trade-tampered"),
          bid,
          offer,
          [side]: { ...order, [field]: changedValue },
          residualBidId: ZERO_BYTES16,
          residualOfferId: ZERO_BYTES16,
          selectedEnergy: 100,
          clearingPrice: 45,
          matchType: 0,
        };

        const matchBatch = {
          matches: [matchData],
          clearingResult: makeClearingResult(),
        };

        await expect(
          tradeMatching.connect(operator).submitMatches([matchBatch]),
        ).to.be.revertedWithCustomError(tradeMatching, "InvalidOrderParams");
        expect(await registry.getStatus(bid.orderId)).to.equal(1); // Open
        expect(await registry.getStatus(offer.orderId)).to.equal(1); // Open
      });
    }
  }

  it("Should fail on price mismatch (Offer > Bid)", async function () {
    const { tradeMatching, registry, buyer, seller, operator, bid, offer, makeClearingResult } =
        await loadFixture(deployMatchingFixture);

    const highOffer = { ...offer, energyRate: 60 };
    await registry.connect(buyer).placeOrder(bid);
    await registry.connect(seller).placeOrder(highOffer);

    const matchData = {
      tradeId: bytes16Id("trade-1"),
      bid,
      offer: highOffer,
      residualBidId: ZERO_BYTES16,
      residualOfferId: ZERO_BYTES16,
      selectedEnergy: 100,
      clearingPrice: 55,
      matchType: 0,
    };

    const matchBatch = {
      matches: [matchData],
      clearingResult: makeClearingResult({ clearingPrice: 55 }),
    };

    await expect(
        tradeMatching.connect(operator).submitMatches([matchBatch]),
    ).to.be.revertedWithCustomError(tradeMatching, "PriceMismatch");
  });
  describe("Uniform pricing in pay-as-clear markets (V2)", function () {
    // Places both order pairs in the given market and returns them.
    async function placeTwoPairs(fixture: any, marketId: string) {
      const { registry, buyer, seller } = fixture;
      const orders = {
        bid: { ...fixture.bid, marketId },
        offer: { ...fixture.offer, marketId },
        bid2: { ...fixture.bid2, marketId },
        offer2: { ...fixture.offer2, marketId },
      };
      await registry.connect(buyer).placeOrder(orders.bid);
      await registry.connect(seller).placeOrder(orders.offer);
      await registry.connect(buyer).placeOrder(orders.bid2);
      await registry.connect(seller).placeOrder(orders.offer2);
      return orders;
    }

    it("Should expose the market's matching algorithm", async function () {
      const { registry, marketId, pacMarketId } = await loadFixture(deployMatchingFixture);
      const controller = await ethers.getContractAt(
        "MarketController",
        await registry.marketController(),
      );
      expect(await controller.getMatchingAlgorithm(marketId)).to.equal(0);
      expect(await controller.getMatchingAlgorithm(pacMarketId)).to.equal(
        MATCHING_ALGORITHM_PAY_AS_CLEAR,
      );
      expect(await controller.getMatchingAlgorithm(bytes16Id("missing"))).to.equal(0);
    });

    it("Should record a pay-as-clear batch whose Standard matches share one price", async function () {
      const fixture = await loadFixture(deployMatchingFixture);
      const { tradeMatching, operator, pacMarketId, standardMatch, makeClearingResult } = fixture;
      const { bid, offer, bid2, offer2 } = await placeTwoPairs(fixture, pacMarketId);

      const batch = {
        matches: [
          standardMatch("trade-1", bid, offer, 45),
          standardMatch("trade-2", bid2, offer2, 45),
        ],
        clearingResult: makeClearingResult({
          marketId: pacMarketId,
          clearingPrice: 45,
          tradedQuantity: 200,
          numTrades: 2,
        }),
      };

      await expect(tradeMatching.connect(operator).submitMatches([batch]))
        .to.emit(tradeMatching, "MarketClearing");
    });

    it("Should reject a pay-as-clear batch whose Standard matches disagree on price", async function () {
      const fixture = await loadFixture(deployMatchingFixture);
      const { tradeMatching, registry, operator, pacMarketId, standardMatch, makeClearingResult } = fixture;
      const { bid, offer, bid2, offer2 } = await placeTwoPairs(fixture, pacMarketId);

      const batch = {
        matches: [
          standardMatch("trade-1", bid, offer, 45),
          standardMatch("trade-2", bid2, offer2, 44),
        ],
        clearingResult: makeClearingResult({
          marketId: pacMarketId,
          clearingPrice: 45,
          tradedQuantity: 200,
          numTrades: 2,
        }),
      };

      await expect(tradeMatching.connect(operator).submitMatches([batch]))
        .to.be.revertedWithCustomError(tradeMatching, "NonUniformClearingPrice");
      expect(await registry.getStatus(bid.orderId)).to.equal(1); // Open
    });

    it("Should let a Preferred match keep its own rate inside a pay-as-clear batch", async function () {
      const fixture = await loadFixture(deployMatchingFixture);
      const { tradeMatching, operator, pacMarketId, standardMatch, makeClearingResult } = fixture;
      const { bid, offer, bid2, offer2 } = await placeTwoPairs(fixture, pacMarketId);

      // The fixture bid prefers the seller at 45; the standard book clears at 42.
      const preferred = { ...standardMatch("trade-1", bid, offer, 45), matchType: 1 };
      const batch = {
        matches: [preferred, standardMatch("trade-2", bid2, offer2, 42)],
        clearingResult: makeClearingResult({
          marketId: pacMarketId,
          clearingPrice: 42,
          tradedQuantity: 200,
          numTrades: 2,
        }),
      };

      await expect(tradeMatching.connect(operator).submitMatches([batch]))
        .to.emit(tradeMatching, "MarketClearing");
    });

    it("Should accept differing Standard prices in a pay-as-bid market", async function () {
      const fixture = await loadFixture(deployMatchingFixture);
      const { tradeMatching, operator, marketId, standardMatch, makeClearingResult } = fixture;
      const { bid, offer, bid2, offer2 } = await placeTwoPairs(fixture, marketId);

      const batch = {
        matches: [
          standardMatch("trade-1", bid, offer, 45),
          standardMatch("trade-2", bid2, offer2, 44),
        ],
        clearingResult: makeClearingResult({
          clearingPrice: 44,
          tradedQuantity: 200,
          numTrades: 2,
        }),
      };

      await expect(tradeMatching.connect(operator).submitMatches([batch]))
        .to.emit(tradeMatching, "MarketClearing");
    });
  });

  describe("Price bounds (V6)", function () {
    it("Should start with no floor and no cap", async function () {
      const { tradeMatching } = await loadFixture(deployMatchingFixture);
      expect(await tradeMatching.priceFloor()).to.equal(0);
      expect(await tradeMatching.priceCap()).to.equal(0);
    });

    it("Should let the admin set bounds and emit the update", async function () {
      const { tradeMatching, admin } = await loadFixture(deployMatchingFixture);
      await expect(tradeMatching.connect(admin).setPriceBounds(10, 100))
        .to.emit(tradeMatching, "PriceBoundsUpdated")
        .withArgs(10, 100);
      expect(await tradeMatching.priceFloor()).to.equal(10);
      expect(await tradeMatching.priceCap()).to.equal(100);
    });

    it("Should reject bounds set by a non-admin", async function () {
      const { tradeMatching, operator } = await loadFixture(deployMatchingFixture);
      await expect(tradeMatching.connect(operator).setPriceBounds(10, 100))
        .to.be.revertedWithCustomError(tradeMatching, "AccessControlUnauthorizedAccount");
    });

    it("Should reject a floor above a non-zero cap", async function () {
      const { tradeMatching, admin } = await loadFixture(deployMatchingFixture);
      await expect(tradeMatching.connect(admin).setPriceBounds(101, 100))
        .to.be.revertedWithCustomError(tradeMatching, "InvalidPriceBounds");
    });

    for (const [label, floor, cap, price] of [
      ["below the floor", 46, 0, 45],
      ["above the cap", 0, 44, 45],
    ] as const) {
      it(`Should reject a match priced ${label}`, async function () {
        const fixture = await loadFixture(deployMatchingFixture);
        const { tradeMatching, registry, buyer, seller, admin, operator, bid, offer, standardMatch, makeClearingResult } = fixture;
        await registry.connect(buyer).placeOrder(bid);
        await registry.connect(seller).placeOrder(offer);
        await tradeMatching.connect(admin).setPriceBounds(floor, cap);

        const batch = {
          matches: [standardMatch("trade-1", bid, offer, price)],
          clearingResult: makeClearingResult({ clearingPrice: price }),
        };

        await expect(tradeMatching.connect(operator).submitMatches([batch]))
          .to.be.revertedWithCustomError(tradeMatching, "PriceOutOfBounds");
        expect(await registry.getStatus(bid.orderId)).to.equal(1); // Open
      });
    }

    it("Should apply the bounds to Preferred matches as well", async function () {
      const fixture = await loadFixture(deployMatchingFixture);
      const { tradeMatching, registry, buyer, seller, admin, operator, bid, offer, standardMatch, makeClearingResult } = fixture;
      await registry.connect(buyer).placeOrder(bid);
      await registry.connect(seller).placeOrder(offer);
      await tradeMatching.connect(admin).setPriceBounds(0, 44);

      const preferred = { ...standardMatch("trade-1", bid, offer, 45), matchType: 1 };
      const batch = {
        matches: [preferred],
        clearingResult: makeClearingResult({ clearingPrice: 45 }),
      };

      await expect(tradeMatching.connect(operator).submitMatches([batch]))
        .to.be.revertedWithCustomError(tradeMatching, "PriceOutOfBounds");
    });

    it("Should record a match inside the configured band", async function () {
      const fixture = await loadFixture(deployMatchingFixture);
      const { tradeMatching, registry, buyer, seller, admin, operator, bid, offer, standardMatch, makeClearingResult } = fixture;
      await registry.connect(buyer).placeOrder(bid);
      await registry.connect(seller).placeOrder(offer);
      await tradeMatching.connect(admin).setPriceBounds(40, 50);

      const batch = {
        matches: [standardMatch("trade-1", bid, offer, 45)],
        clearingResult: makeClearingResult({ clearingPrice: 45 }),
      };

      await expect(tradeMatching.connect(operator).submitMatches([batch]))
        .to.emit(tradeMatching, "TradeMatched");
    });
  });
});
