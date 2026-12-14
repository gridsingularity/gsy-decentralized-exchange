# GSY DEX Flexibility Market: Computational Foundation

This page specifies the computational foundation for the GSY DEX v.2 flexibility market operation. It is released as part of the GSY DEX v.2 under the [AGPL v.3 licence](https://github.com/gridsingularity/gsy-decentralized-exchange/blob/GSYDEXv2/LICENSE) and covers:

1. the AC power flow model and its Newton-Raphson solution,
2. the network sensitivity coefficients,
3. the flexibility clearing optimisation and its pricing, and
4. the inter-community market at the point of common coupling (PCC).


## Pipeline

The flexibility market runs after the spot market, once per one-minute subperiod of the 15-minute delivery slot, on the latest power measurements.

```mermaid
flowchart LR
    IN["Measured nodal power<br/>network data<br/>flexibility offers"] --> PF["AC power flow<br/>Newton-Raphson"]
    PF --> CHK{"Limit violated or<br/>external buyer?"}
    CHK -- "no" --> NONE["No procurement"]
    CHK -- "yes" --> SENS["Sensitivity<br/>coefficients"]
    SENS --> LP["Clearing<br/>optimisation"]
    LP --> OUT["Activations<br/>and prices"]
```

## Notation

| Symbol | Meaning |
| --- | --- |
| $i = 0, \dots, N$ | Network nodes; node $0$ is the PCC and slack node |
| $\mathcal{L}$, $\mathcal{P}$ | Sets of lines and of prosumers |
| $\lvert V_{i} \rvert$, $\delta_{i}$ | Voltage magnitude and angle at node $i$ |
| $P_{i}$, $Q_{i}$ | Net active and reactive power at node $i$ (positive = net generation) |
| $P_{ij}$ | Active power flow from node $i$ to node $j$ |
| $r_{ij}$, $x_{ij}$ | Line resistance and reactance |
| $G_{ij} + jB_{ij}$ | Element $Y_{ij}$ of the bus admittance matrix |
| $c_{p}^{up}$, $c_{p}^{dn}$ | Offer prices of prosumer $p$ (currency/kW) |
| $F_{p}^{up}$, $F_{p}^{dn}$ | Offer volumes of prosumer $p$ (kW) |
| $flx_{p}^{up}$, $flx_{p}^{dn}$ | Activated upward and downward flexibility (kW) |
| $A$ | Prosumer-to-node mapping matrix |

Upward flexibility increases the net export of a prosumer; downward flexibility decreases
it. Below, $\delta_{ij} = \delta_{i} - \delta_{j}$.

## 1. AC Power Flow

All nodes except the slack are PQ nodes: $P_{i}$ and $Q_{i}$ are known, voltages are unknown. Where reactive power is not measured, $Q_{i} = P_{i} \tan\varphi$ for an assumed power factor. The bus admittance matrix has $Y_{ij} = -1/z_{ij}$ for connected nodes and $Y_{ii}$ equal to the sum of the admittances connected to node $i$. The power flow equations at each non-slack node are:

```math
\begin{aligned}
P_{i} &= \sum_{j} \lvert V_{i} \rvert \lvert V_{j} \rvert \left( G_{ij} \cos\delta_{ij} + B_{ij} \sin\delta_{ij} \right) \\
Q_{i} &= \sum_{j} \lvert V_{i} \rvert \lvert V_{j} \rvert \left( G_{ij} \sin\delta_{ij} - B_{ij} \cos\delta_{ij} \right)
\end{aligned} \qquad (1)
```

**Newton-Raphson.** Starting from a flat start ($\delta = 0$, $\lvert V \rvert = 1$ p.u.), each iteration computes the mismatches between specified and calculated power, solves a linear system with the Jacobian $J$, and updates the state:

```math
\begin{bmatrix} \Delta P \\ \Delta Q \end{bmatrix} = \begin{bmatrix} P^{spec} - P \\ Q^{spec} - Q \end{bmatrix} = J \begin{bmatrix} \Delta \delta \\ \Delta \lvert V \rvert \end{bmatrix}, \qquad J = \begin{bmatrix} \dfrac{\partial P}{\partial \delta} & \dfrac{\partial P}{\partial \lvert V \rvert} \\[2ex] \dfrac{\partial Q}{\partial \delta} & \dfrac{\partial Q}{\partial \lvert V \rvert} \end{bmatrix} \qquad (2)
```

The Jacobian elements are, for $i \neq j$:

```math
\begin{aligned}
\frac{\partial P_{i}}{\partial \delta_{j}} &= \lvert V_{i} \rvert \lvert V_{j} \rvert \left( G_{ij} \sin\delta_{ij} - B_{ij} \cos\delta_{ij} \right) &
\frac{\partial P_{i}}{\partial \lvert V_{j} \rvert} &= \lvert V_{i} \rvert \left( G_{ij} \cos\delta_{ij} + B_{ij} \sin\delta_{ij} \right) \\
\frac{\partial Q_{i}}{\partial \delta_{j}} &= -\lvert V_{i} \rvert \lvert V_{j} \rvert \left( G_{ij} \cos\delta_{ij} + B_{ij} \sin\delta_{ij} \right) &
\frac{\partial Q_{i}}{\partial \lvert V_{j} \rvert} &= \lvert V_{i} \rvert \left( G_{ij} \sin\delta_{ij} - B_{ij} \cos\delta_{ij} \right)
\end{aligned} \qquad (3)
```

and for $i = j$:

```math
\begin{aligned}
\frac{\partial P_{i}}{\partial \delta_{i}} &= -Q_{i} - B_{ii} \lvert V_{i} \rvert^{2} &
\frac{\partial P_{i}}{\partial \lvert V_{i} \rvert} &= \frac{P_{i}}{\lvert V_{i} \rvert} + G_{ii} \lvert V_{i} \rvert \\
\frac{\partial Q_{i}}{\partial \delta_{i}} &= P_{i} - G_{ii} \lvert V_{i} \rvert^{2} &
\frac{\partial Q_{i}}{\partial \lvert V_{i} \rvert} &= \frac{Q_{i}}{\lvert V_{i} \rvert} - B_{ii} \lvert V_{i} \rvert
\end{aligned} \qquad (4)
```

The iteration stops when the largest mismatch is below a tolerance $\varepsilon$ (default $10^{-6}$ p.u., at most 20 iterations). If it does not converge, the subperiod is not cleared and no flexibility is dispatched.

**Line flows.** From the converged voltages, the active power flow of each line is:

```math
P_{ij} = \frac{r_{ij} \lvert V_{i} \rvert^{2} - r_{ij} \lvert V_{i} \rvert \lvert V_{j} \rvert \cos\delta_{ij} + x_{ij} \lvert V_{i} \rvert \lvert V_{j} \rvert \sin\delta_{ij}}{r_{ij}^{2} + x_{ij}^{2}} \qquad (5)
```

The power imported at the PCC, $P_{PCC}^{base}$, is the sum of the flows on the lines leaving node $0$.

## 2. Network Sensitivity Coefficients

The coefficients linearise the network around the converged operating point, so that the clearing does not have to re-solve the power flow for every candidate dispatch. They are recomputed every subperiod. The inverse Jacobian maps power changes to state changes:

```math
\begin{bmatrix} \Delta \delta \\ \Delta \lvert V \rvert \end{bmatrix} = \begin{bmatrix} J_{\delta P}^{-1} & J_{\delta Q}^{-1} \\ J_{VP}^{-1} & J_{VQ}^{-1} \end{bmatrix} \begin{bmatrix} \Delta P \\ \Delta Q \end{bmatrix} \qquad (6)
```

Only active power is adjusted ($\Delta Q = 0$), which gives the **voltage sensitivity matrix**:

```math
S_{P}^{V} = J_{VP}^{-1}, \qquad \Delta \lvert V \rvert \approx S_{P}^{V} \cdot \Delta P \qquad (7)
```

For the line flows, (5) is differentiated with respect to the state. Each line has four non-zero derivatives, with $d_{ij} = r_{ij}^{2} + x_{ij}^{2}$:

```math
\begin{aligned}
\frac{\partial P_{ij}}{\partial \delta_{i}} &= -\frac{\partial P_{ij}}{\partial \delta_{j}} = \frac{\lvert V_{i} \rvert \lvert V_{j} \rvert \left( r_{ij} \sin\delta_{ij} + x_{ij} \cos\delta_{ij} \right)}{d_{ij}} \\
\frac{\partial P_{ij}}{\partial \lvert V_{i} \rvert} &= \frac{r_{ij} \left( 2 \lvert V_{i} \rvert - \lvert V_{j} \rvert \cos\delta_{ij} \right) + x_{ij} \lvert V_{j} \rvert \sin\delta_{ij}}{d_{ij}} \\
\frac{\partial P_{ij}}{\partial \lvert V_{j} \rvert} &= \frac{\lvert V_{i} \rvert \left( x_{ij} \sin\delta_{ij} - r_{ij} \cos\delta_{ij} \right)}{d_{ij}}
\end{aligned} \qquad (8)
```

Collecting them for all lines into the matrices $PF_{\delta}$ and $PF_{\lvert V \rvert}$, the chain rule gives the **power flow sensitivity matrix**:

```math
S_{P}^{PF} = PF_{\delta} \cdot J_{\delta P}^{-1} + PF_{\lvert V \rvert} \cdot J_{VP}^{-1}, \qquad \Delta PF \approx S_{P}^{PF} \cdot \Delta P \qquad (9)
```

## 3. Flexibility Clearing Optimisation

Each prosumer offers a price and a maximum volume per direction. The clearing finds the minimum-cost activations that bring all voltages and line flows within their limits. It is a linear programme (LP):

```math
\begin{aligned}
\min \quad & \sum_{p \in \mathcal{P}} \left( c_{p}^{up} \, flx_{p}^{up} + c_{p}^{dn} \, flx_{p}^{dn} \right) \\
\text{s.t.} \quad & V^{min} \le \lvert V^{base} \rvert + S_{P}^{V} \cdot \Delta P \le V^{max} \\
& PF^{min} \le PF^{base} + S_{P}^{PF} \cdot \Delta P \le PF^{max} \\
& \Delta P = A \cdot \left( flx^{up} - flx^{dn} \right) \\
& 0 \le flx^{up} \le F^{up}, \quad 0 \le flx^{dn} \le F^{dn}
\end{aligned} \qquad (10)
```

The voltage and line limits are tightened by a security margin that covers measurement, latency and linearisation error. If the offered flexibility cannot resolve the violations, the limits are relaxed with priced slack variables, which makes the residual violation explicit.

Assumptions: only active power flexibility is modelled, line limits are on active power, and the network is treated as balanced three-phase.

### Pricing

Let $\mu^{\pm}$ and $\nu^{\pm}$ be the dual variables of the upper (+) and lower (−) voltage and line limits, and $\gamma_{p}$ the dual of the capacity limit of prosumer $p$. The marginal network value of an injection at each node is:

```math
\lambda^{net} = \left( S_{P}^{V} \right)^{T} \left( \mu^{-} - \mu^{+} \right) + \left( S_{P}^{PF} \right)^{T} \left( \nu^{-} - \nu^{+} \right) \qquad (11)
```

Under **cost-reflective nodal pricing**, each dispatched prosumer is paid its offer price plus a scarcity rent, which is non-zero only when its offered volume is fully used. By the optimality conditions this equals the network value at its node:

```math
\lambda_{p}^{up} = c_{p}^{up} + \gamma_{p}^{up} = \left[ A^{T} \lambda^{net} \right]_{p}, \qquad \lambda_{p}^{dn} = c_{p}^{dn} + \gamma_{p}^{dn} = -\left[ A^{T} \lambda^{net} \right]_{p} \qquad (12)
```

The same clearing solution supports three pricing rules; only the settlement differs:

| Pricing rule | Price paid to a dispatched prosumer |
| --- | --- |
| Cost-reflective nodal (default, intra-community) | Offer price plus scarcity rent, equation (12) |
| Pay-as-clear | One uniform price: the offer price of the marginal accepted provider |
| Pay-as-bid | Its own offer price |

The dual solution of a degenerate LP is not unique, so the dual variables are submitted with the clearing result and prices are verified, not recomputed.

## 4. Inter-Community Market

Two flexibility markets run in parallel per community and delivery slot. In the **intra-community market** (section 3) the DSO procures flexibility to keep the community grid within its limits. In the **inter-community market** the community sells its aggregated flexibility at the PCC to external buyers, such as the DSO, aggregators or other communities. Both operate on the same assets, and any activation also changes the PCC power flow:

```math
P_{PCC}\left( \Delta P \right) = P_{PCC}^{base} + e_{PCC}^{T} \cdot S_{P}^{PF} \cdot \Delta P \qquad (13)
```

where $e_{PCC}$ selects the lines connected to node $0$. The coupling is resolved by a staged clearing in each subperiod:

```mermaid
flowchart LR
    S1["1. Internal clearing<br/>(computation only)"] --> S2["2. Available flexibility<br/>and reserve price at the PCC"]
    S2 --> S3["3. Auction<br/>at the PCC"]
    S3 --> S4["4. Final dispatch"]
```

**1. Internal clearing.** Problem (10) is solved with cost $C_{int}^{\ast}$. Nothing is committed yet. Its effect on the PCC, $\Delta P_{PCC}^{\ast}$, fixes the direction left for external buyers: upward only if it is negative, downward only if positive, both if zero.

**2. Available flexibility.** Two LPs with the constraints of (10) give the maximum upward and downward flexibility the community can deliver at the PCC without violating any internal limit:

```math
\begin{aligned}
\bar{F}_{PCC}^{up} &= \max \; e_{PCC}^{T} \cdot S_{P}^{PF} \cdot A \cdot ( flx^{dn} - flx^{up} ) \\
\bar{F}_{PCC}^{dn} &= \max \; e_{PCC}^{T} \cdot S_{P}^{PF} \cdot A \cdot ( flx^{up} - flx^{dn} )
\end{aligned} \qquad (14)
```

The community offer is priced at no less than its incremental cost $\Delta C = C_{ext}^{\ast} - C_{int}^{\ast}$, where $C_{ext}^{\ast}$ is the cost of (10) with the PCC delivery constraint (15) for a given volume. This is the reserve price, to which the community manager may add a margin.

**3. Auction.** External buyers bid a direction, volume and price. Bids and community offers are matched pay-as-bid (default) per direction, bids in descending and offers in ascending price order. The volume awarded to a community stays within its available flexibility. Several communities and buyers can take part in one auction, which is created per PCC area.

**4. Final dispatch.** Problem (10) is solved again with the awarded upward and downward volumes $Q_{PCC}^{aw}$ as a delivery constraint:

```math
e_{PCC}^{T} \cdot S_{P}^{PF} \cdot \Delta P = -\left( Q_{PCC}^{aw,up} - Q_{PCC}^{aw,dn} \right) \qquad (15)
```

This single dispatch serves both markets, so no asset is committed twice, and it supersedes the result of step 1. If nothing is traded at the PCC, the dispatch of step 1 is activated as it stands.
