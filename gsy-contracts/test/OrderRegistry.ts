import {
  loadFixture,
  time,
} from "@nomicfoundation/hardhat-toolbox/network-helpers";
import { expect } from "chai";
import { ethers } from "hardhat";
import {
  bytes16Id,
  createOpenMarket,
  deployUpgradeableContract,
  ENERGY_TYPE_GREEN,
  ENERGY_TYPE_NONE,
  newMarket,
  ORDER_TYPE_BID,
  OPEN_MARKET_DURATION,
  ZERO_BYTES16,
} from "./utils";

describe("OrderRegistry", function () {
  async function deployRegistryFixture() {
    const [admin, communityClient, proxy, other, actorWallet] = await ethers.getSigners();

    const controller = await deployUpgradeableContract("MarketController", [
      admin.address,
    ]);
    const actorRegistry = await deployUpgradeableContract("ActorRegistry", [
      admin.address,
    ]);
    const registry = await deployUpgradeableContract("OrderRegistry", [
      admin.address,
      await controller.getAddress(),
    ]);

    const actorId = bytes16Id("owner:user");
    const marketId = bytes16Id("market-1");
    const ORCHESTRATOR_ROLE = await controller.ORCHESTRATOR_ROLE();
    await controller.grantRole(ORCHESTRATOR_ROLE, admin.address);
    const market = await createOpenMarket(controller, marketId);

    await actorRegistry.registerActor(actorId, actorWallet.address);
    await actorRegistry.connect(actorWallet).setProxy(actorId, proxy.address, true);
    const COMMUNITY_CLIENT_ROLE = await registry.COMMUNITY_CLIENT_ROLE();
    await registry.grantRole(COMMUNITY_CLIENT_ROLE, communityClient.address);

    const baseOrder = {
      orderId: bytes16Id("order-1"),
      createdBy: actorId,
      marketId: marketId,
      timeSlot: market.deliveryStartTime,
      creationTime: 900,
      energy: 100,
      energyRate: 50,
      energySourceMask: ENERGY_TYPE_GREEN,
      energyType: ENERGY_TYPE_NONE,
      isBid: ORDER_TYPE_BID,
      preferredTradingPartners: [bytes16Id("actor:preferred-partner")],
      preferredEnergyRate: 45,
    };

    return {
      registry,
      controller,
      admin,
      actorWallet,
      COMMUNITY_CLIENT_ROLE,
      communityClient,
      proxy,
      other,
      baseOrder,
      marketId,
    };
  }

  it("Should place order successfully", async function () {
    const { registry, communityClient, baseOrder } = await loadFixture(
      deployRegistryFixture,
    );

    await expect(registry.connect(communityClient).placeOrder(baseOrder))
      .to.emit(registry, "OrderPlaced")
      .withArgs(
        baseOrder.orderId,
        baseOrder.createdBy,
        baseOrder.marketId,
        baseOrder.timeSlot,
        baseOrder.creationTime,
        baseOrder.energy,
        baseOrder.energyRate,
        baseOrder.energySourceMask,
        baseOrder.energyType,
        baseOrder.isBid,
        baseOrder.preferredTradingPartners,
        baseOrder.preferredEnergyRate,
      );

    expect(await registry.getStatus(baseOrder.orderId)).to.equal(1); // Open
    const storedOrder = await registry.getOrder(baseOrder.orderId);
    expect(storedOrder.preferredTradingPartners).to.deep.equal(
      baseOrder.preferredTradingPartners,
    );
    expect(storedOrder.preferredEnergyRate).to.equal(
      baseOrder.preferredEnergyRate,
    );
  });

  it("Should reject unsupported source bits and malformed partner sets", async function () {
    const { registry, communityClient, baseOrder } = await loadFixture(deployRegistryFixture);
    const [a, b] = [bytes16Id("owner-a"), bytes16Id("owner-b")].sort();
    for (const preferences of [
      { energySourceMask: 64 }, { preferredTradingPartners: [ZERO_BYTES16] },
      { preferredTradingPartners: [a, a] }, { preferredTradingPartners: [b, a] },
    ]) {
      await expect(registry.connect(communityClient).placeOrder({ ...baseOrder, ...preferences }))
        .to.be.revertedWithCustomError(registry, "InvalidOrderParams");
    }
  });

  for (const isBid of [true, false]) {
    it(`Should reject a zero-energy ${isBid ? "bid" : "offer"} but accept one unit at zero price`, async function () {
      const { registry, communityClient, baseOrder } = await loadFixture(deployRegistryFixture);
      const client = registry.connect(communityClient);
      const order = { ...baseOrder, isBid, energyRate: 0 };
      await expect(client.placeOrder({ ...order, energy: 0 }))
        .to.be.revertedWithCustomError(registry, "InvalidOrderParams");
      expect(await registry.getStatus(order.orderId)).to.equal(0);
      await expect(client.placeOrder({ ...order, energy: 1 })).to.emit(registry, "OrderPlaced");
    });

    it(`Should require the exact market delivery start for each ${isBid ? "bid" : "offer"}`, async function () {
      const { registry, communityClient, baseOrder } = await loadFixture(deployRegistryFixture);
      const order = { ...baseOrder, isBid };
      const client = registry.connect(communityClient);
      for (const offset of [-1, 1, 3600]) {
        await expect(client.placeOrder({ ...order, timeSlot: order.timeSlot + offset }))
          .to.be.revertedWithCustomError(registry, "DeliverySlotMismatch");
      }
      expect(await registry.getStatus(order.orderId)).to.equal(0);
      await expect(client.placeOrder(order)).to.emit(registry, "OrderPlaced");
    });
  }

  it("Should revert if market is closed", async function () {
    const { registry, controller, communityClient, baseOrder, marketId } =
      await loadFixture(deployRegistryFixture);
    await time.increase(OPEN_MARKET_DURATION);

    await expect(
      registry.connect(communityClient).placeOrder(baseOrder),
    ).to.be.revertedWithCustomError(registry, "MarketClosed");
  });

  it("Should revert if market has not opened yet", async function () {
    const { registry, controller, communityClient, baseOrder } =
      await loadFixture(deployRegistryFixture);
    const futureMarketId = bytes16Id("market-future");
    const latest = await time.latest();
    await controller.createMarkets([
      newMarket(futureMarketId, {
        openingTime: latest + 600,
        closingTime: latest + 1200,
      }),
    ]);

    await expect(
      registry
        .connect(communityClient)
        .placeOrder({ ...baseOrder, marketId: futureMarketId }),
    ).to.be.revertedWithCustomError(registry, "MarketClosed");
  });

  it("Should revert if market does not exist", async function () {
    const { registry, communityClient, baseOrder } = await loadFixture(
      deployRegistryFixture,
    );

    await expect(
      registry
        .connect(communityClient)
        .placeOrder({ ...baseOrder, marketId: bytes16Id("unknown-market") }),
    ).to.be.revertedWithCustomError(registry, "MarketClosed");
  });

  it("Should reject actor wallets and delegates without a service role", async function () {
    const { registry, communityClient, actorWallet, proxy, admin, baseOrder } = await loadFixture(
      deployRegistryFixture,
    );

    for (const caller of [actorWallet, proxy, admin]) {
      await expect(registry.connect(caller).placeOrder(baseOrder))
        .to.be.revertedWithCustomError(registry, "Unauthorized");
    }
    await registry.connect(communityClient).placeOrder(baseOrder);
    for (const caller of [actorWallet, proxy, admin]) {
      await expect(registry.connect(caller).cancelOrder(baseOrder))
        .to.be.revertedWithCustomError(registry, "Unauthorized");
    }
    expect(await registry.getStatus(baseOrder.orderId)).to.equal(1);
  });

  it("Should authorize multiple clients and revoke each independently", async function () {
    const { registry, controller, communityClient, other, COMMUNITY_CLIENT_ROLE, baseOrder } =
      await loadFixture(deployRegistryFixture);
    const secondMarket = await createOpenMarket(controller, bytes16Id("second-market"), {
      communityId: bytes16Id("second-community"),
    });
    const secondOrder = {
      ...baseOrder,
      orderId: bytes16Id("second-order"),
      createdBy: bytes16Id("second-owner"),
      marketId: secondMarket.marketId,
      timeSlot: secondMarket.deliveryStartTime,
    };
    await registry.grantRole(COMMUNITY_CLIENT_ROLE, other.address);
    await registry.connect(communityClient).placeOrder(baseOrder);
    await registry.connect(other).placeOrder(secondOrder);

    await registry.revokeRole(COMMUNITY_CLIENT_ROLE, communityClient.address);
    expect(await registry.hasRole(COMMUNITY_CLIENT_ROLE, communityClient.address)).to.equal(false);
    expect(await registry.hasRole(COMMUNITY_CLIENT_ROLE, other.address)).to.equal(true);
    await expect(registry.connect(communityClient).placeOrder({ ...baseOrder, orderId: bytes16Id("third-order") }))
      .to.be.revertedWithCustomError(registry, "Unauthorized");
    await expect(registry.connect(communityClient).cancelOrder(baseOrder))
      .to.be.revertedWithCustomError(registry, "Unauthorized");
    // Service authorization is global; community eligibility is checked off-chain.
    await registry.connect(other).cancelOrder(baseOrder);
    await registry.grantRole(COMMUNITY_CLIENT_ROLE, communityClient.address);
    await registry.connect(communityClient).cancelOrder(secondOrder);
    expect(await registry.getStatus(baseOrder.orderId)).to.equal(3);
    expect(await registry.getStatus(secondOrder.orderId)).to.equal(3);
  });

  it("Should reserve service role grants and revocations for the administrator", async function () {
    const { registry, communityClient, other, COMMUNITY_CLIENT_ROLE } =
      await loadFixture(deployRegistryFixture);
    for (const caller of [communityClient, other]) {
      await expect(registry.connect(caller).grantRole(COMMUNITY_CLIENT_ROLE, other.address))
        .to.be.revertedWithCustomError(registry, "AccessControlUnauthorizedAccount")
        .withArgs(caller.address, await registry.DEFAULT_ADMIN_ROLE());
      await expect(registry.connect(caller).revokeRole(COMMUNITY_CLIENT_ROLE, communityClient.address))
        .to.be.revertedWithCustomError(registry, "AccessControlUnauthorizedAccount")
        .withArgs(caller.address, await registry.DEFAULT_ADMIN_ROLE());
    }
  });

  it("Should keep submission and matching permissions independent", async function () {
    const { registry, communityClient, other, baseOrder } = await loadFixture(deployRegistryFixture);
    const matchingRole = await registry.MATCHING_ROLE();
    await registry.grantRole(matchingRole, other.address);
    await expect(registry.connect(other).placeOrder(baseOrder))
      .to.be.revertedWithCustomError(registry, "Unauthorized");
    await registry.connect(communityClient).placeOrder(baseOrder);
    await expect(registry.connect(other).cancelOrder(baseOrder))
      .to.be.revertedWithCustomError(registry, "Unauthorized");
    for (const action of [
      () => registry.connect(communityClient).fillOrder(baseOrder.orderId, baseOrder.energy, ZERO_BYTES16),
      () => registry.connect(communityClient).markExecuted(baseOrder.orderId),
      () => registry.connect(communityClient).updateStatus(baseOrder.orderId, 2),
    ]) {
      await expect(action()).to.be.revertedWithCustomError(registry, "AccessControlUnauthorizedAccount")
        .withArgs(communityClient.address, matchingRole);
    }
    await registry.connect(other).fillOrder(baseOrder.orderId, baseOrder.energy, ZERO_BYTES16);
    expect(await registry.getStatus(baseOrder.orderId)).to.equal(6);
  });

  it("Should expire only open orders in the closed market, not at delivery time", async function () {
    const { registry, controller, communityClient, baseOrder, marketId } =
      await loadFixture(deployRegistryFixture);
    const now = await time.latest();
    const otherMarket = await createOpenMarket(controller, bytes16Id("other-market"), {
      closingTime: now + 2 * OPEN_MARKET_DURATION,
      deliveryStartTime: now,
      deliveryEndTime: now + 900,
    });
    const otherOrder = {
      ...baseOrder,
      orderId: bytes16Id("other-order"),
      marketId: otherMarket.marketId,
      timeSlot: otherMarket.deliveryStartTime,
    };
    await registry.connect(communityClient).placeOrder(baseOrder);
    await registry.connect(communityClient).placeOrder(otherOrder);
    expect(await time.latest()).to.be.greaterThan(otherOrder.timeSlot);
    expect(await registry.getStatus(otherOrder.orderId)).to.equal(1); // Open

    await time.increase(OPEN_MARKET_DURATION);
    expect(await registry.getStatus(baseOrder.orderId)).to.equal(4); // Expired
    expect(await registry.orderStatus(baseOrder.orderId)).to.equal(4);
    expect(await registry.getStatus(otherOrder.orderId)).to.equal(1);
    expect(await registry.getStatus(bytes16Id("unknown"))).to.equal(0);
    await expect(registry.connect(communityClient).cancelOrder(baseOrder))
      .to.be.revertedWithCustomError(registry, "OrderNotOpen");
  });

  it("Should not revive expired orders by recreating the same market", async function () {
    const { registry, controller, communityClient, baseOrder, marketId } =
      await loadFixture(deployRegistryFixture);
    await registry.connect(communityClient).placeOrder(baseOrder);
    await time.increase(OPEN_MARKET_DURATION);
    await expect(createOpenMarket(controller, marketId))
      .to.be.revertedWithCustomError(controller, "InvalidMarket")
      .withArgs(marketId);
    expect(await controller.isMarketOpen(marketId)).to.equal(false);
    expect(await registry.getStatus(baseOrder.orderId)).to.equal(4);
    expect(await registry.orderStatus(baseOrder.orderId)).to.equal(4);

    await registry.grantRole(await registry.MATCHING_ROLE(), communityClient.address);
    await expect(registry.connect(communityClient).fillOrder(baseOrder.orderId, baseOrder.energy, ZERO_BYTES16))
      .to.be.revertedWithCustomError(registry, "OrderNotOpen");
    const newOrder = { ...baseOrder, orderId: bytes16Id("new-order") };
    await expect(registry.connect(communityClient).placeOrder(newOrder))
      .to.be.revertedWithCustomError(registry, "MarketClosed");
    const market = await createOpenMarket(controller, bytes16Id("new-market"));
    await registry.connect(communityClient).placeOrder({
      ...newOrder,
      marketId: market.marketId,
      timeSlot: market.deliveryStartTime,
    });
    expect(await registry.getStatus(newOrder.orderId)).to.equal(1);
  });

  for (const isBid of [true, false]) {
    it(`Should expire a residual ${isBid ? "bid" : "offer"} without changing consumed or cancelled orders`, async function () {
      const { registry, controller, communityClient, baseOrder, marketId } =
        await loadFixture(deployRegistryFixture);
      await registry.grantRole(await registry.MATCHING_ROLE(), communityClient.address);
      const partial = { ...baseOrder, isBid };
      const filled = { ...baseOrder, orderId: bytes16Id("filled") };
      const cancelled = { ...baseOrder, orderId: bytes16Id("cancelled") };
      for (const order of [partial, filled, cancelled]) {
        await registry.connect(communityClient).placeOrder(order);
      }
      const residualId = bytes16Id("residual");
      await registry.connect(communityClient).fillOrder(partial.orderId, 40, residualId);
      await registry.connect(communityClient).fillOrder(filled.orderId, 100, ZERO_BYTES16);
      await registry.connect(communityClient).cancelOrder(cancelled);
      await time.increase(OPEN_MARKET_DURATION);
      expect(await registry.getStatus(partial.orderId)).to.equal(5); // PartiallyFilled
      expect(await registry.getStatus(filled.orderId)).to.equal(6); // Filled
      expect(await registry.getStatus(cancelled.orderId)).to.equal(3); // Cancelled
      expect(await registry.getStatus(residualId)).to.equal(4);
    });
  }

  it("Should reject an unregistered service", async function () {
    const { registry, other, baseOrder } = await loadFixture(
      deployRegistryFixture,
    );
    await expect(
      registry.connect(other).placeOrder(baseOrder),
    ).to.be.revertedWithCustomError(registry, "Unauthorized");
  });

  it("Should reject unsupported energy metadata values", async function () {
    const { registry, communityClient, baseOrder } = await loadFixture(
      deployRegistryFixture,
    );

    await expect(
      registry
        .connect(communityClient)
        .placeOrder({ ...baseOrder, energySourceMask: 99 }),
    ).to.be.revertedWithCustomError(registry, "InvalidOrderParams");

    await expect(
      registry.connect(communityClient).placeOrder({ ...baseOrder, energyType: 99 }),
    ).to.be.revertedWithCustomError(registry, "InvalidOrderParams");
  });

  it("Should cancel an open order", async function () {
    const { registry, communityClient, baseOrder } = await loadFixture(
      deployRegistryFixture,
    );
    await registry.connect(communityClient).placeOrder(baseOrder);

    await expect(registry.connect(communityClient).cancelOrder(baseOrder))
      .to.emit(registry, "OrderCancelled")
      .withArgs(baseOrder.orderId);

    expect(await registry.getStatus(baseOrder.orderId)).to.equal(3); // Cancelled
  });

  it("Should reject cancellation with mismatched owner details", async function () {
    const { registry, communityClient, baseOrder } = await loadFixture(
      deployRegistryFixture,
    );
    await registry.connect(communityClient).placeOrder(baseOrder);

    const tamperedOrder = {
      ...baseOrder,
      createdBy: bytes16Id("actor:other"),
    };

    await expect(
      registry.connect(communityClient).cancelOrder(tamperedOrder),
    ).to.be.revertedWithCustomError(registry, "Unauthorized");
  });
});
