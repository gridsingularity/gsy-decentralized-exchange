@ewds
Feature: Order lifecycle notifications over EWDS
  Scenario Outline: Submissions and notifications produce a verified <verdict> trade
    Given the GSY DEX services are running
    And FOS listens for order status notifications
    And FOS listens for trade status notifications
    And the DEX service accounts are authorized
    When the Market Orchestrator opens the Spot market for the current delivery slot
    And forecasts of 10 energy are submitted
    And a bid by "alice" preferring "charlie" and "bob" for hydro or PV and a PV offer by "bob" are published on EWDS
    Then the matching engine matches the bid and offer on-chain
    And the trade has "alice" as buyer and "bob" as seller
    And the trade is Matched before delivery verification
    And FOS receives the Matched trade notification
    And FOS receives "submitted" notifications for both traded orders
    And FOS receives "filled" notifications for both traded orders
    When measurements of <energy> energy for facilities are submitted
    Then delivery verification marks the trade <verdict> and both orders Executed
    And FOS receives the <verdict> trade notification
    And FOS receives "executed" notifications for both traded orders
    And FOS receives rejections for unknown facilities, markets, preferred partners and cross-community orders without storing them

    Examples:
      | energy | verdict   |
      | 2      | Executed  |
      | 1      | Penalized |
