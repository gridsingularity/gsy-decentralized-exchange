use anyhow::{ensure, Context, Result};
use ethers::{prelude::*, types::transaction::eip2718::TypedTransaction, utils::keccak256};
use serde::{Deserialize, Serialize};

pub type ChainSigner = SignerMiddleware<Provider<Ws>, LocalWallet>;

#[derive(Clone, Serialize, Deserialize)]
pub struct SignedTransaction(Bytes);

pub enum Progress {
    Mined(TransactionReceipt),
    Displaced(SignedTransaction),
}

impl SignedTransaction {
    pub async fn prepare(client: &ChainSigner, mut tx: TypedTransaction) -> Result<Self> {
        client
            .fill_transaction(&mut tx, Some(BlockNumber::Pending.into()))
            .await?;
        let signature = client.signer().sign_transaction(&tx).await?;
        Ok(Self(tx.rlp_signed(&signature)))
    }

    pub fn hash(&self) -> H256 {
        keccak256(&self.0).into()
    }

    /// Both sides of an ambiguous broadcast use the exact same signed bytes,
    /// including nonce, business IDs and calldata, unless a different mined
    /// transaction provably consumed the nonce. Journal any replacement before sending it.
    pub async fn reconcile(&self, client: &ChainSigner) -> Result<Progress> {
        let hash = self.hash();
        if let Some(receipt) = client.get_transaction_receipt(hash).await? {
            return Ok(Progress::Mined(receipt));
        }
        if client.get_transaction(hash).await?.is_none() {
            let pending = match client.send_raw_transaction(self.0.clone()).await {
                Ok(pending) => pending,
                Err(error) => {
                    if let Some(tx) = self.displaced(client).await? {
                        return Ok(Progress::Displaced(tx));
                    }
                    return Err(error.into());
                }
            };
            ensure!(
                pending.tx_hash() == hash,
                "RPC returned another transaction hash"
            );
        }
        PendingTransaction::new(hash, client.provider())
            .await?
            .map(Progress::Mined)
            .with_context(|| format!("No receipt for {hash:?}; retaining signed transaction"))
    }

    async fn displaced(&self, client: &ChainSigner) -> Result<Option<Self>> {
        let (mut tx, _) = TypedTransaction::decode_signed(&ethers::utils::rlp::Rlp::new(&self.0))?;
        let nonce = *tx.nonce().context("Signed transaction without a nonce")?;
        let address = client.address();
        let mut hi = client.get_block_number().await?.as_u64();
        if client
            .get_transaction_count(address, Some(hi.into()))
            .await?
            <= nonce
        {
            return Ok(None);
        }
        // A shared wallet can consume this nonce between signing and broadcast.
        // Absence of a receipt alone is not proof; identify the mined transaction.
        let mut lo = 0;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if client
                .get_transaction_count(address, Some(mid.into()))
                .await?
                > nonce
            {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        let block = client
            .get_block_with_txs(hi)
            .await?
            .context("Cannot identify mined transaction")?;
        let used = block
            .transactions
            .iter()
            .find(|t| t.from == address && t.nonce == nonce)
            .context("Cannot identify transaction that consumed the nonce")?;
        if used.hash == self.hash() {
            return Ok(None);
        }
        tx.set_nonce(
            client
                .get_transaction_count(address, Some(BlockNumber::Pending.into()))
                .await?,
        );
        Ok(Some(Self::prepare(client, tx).await?))
    }
}
