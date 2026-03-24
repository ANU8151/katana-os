#![allow(dead_code)]

use crate::client::KatanaClient;
use crate::error::Result;

pub struct MultiNodeClient {
    pub nodes: Vec<String>,
    pub clients: Vec<KatanaClient>,
}

impl MultiNodeClient {
    pub async fn connect_all(nodes: &[String]) -> Result<Self> {
        let mut clients = Vec::new();
        for node in nodes {
            let client =
                KatanaClient::from_endpoint(node, &crate::client::TlsOverride::none()).await?;
            clients.push(client);
        }
        Ok(Self {
            nodes: nodes.to_vec(),
            clients,
        })
    }
}
