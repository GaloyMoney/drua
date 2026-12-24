use sqlx::PgPool;

use es_entity::*;

use crate::pagination::PageExt as _;
use crate::primitives::*;

use super::entity::*;

#[derive(EsRepo, Clone)]
#[es_repo(
    entity = "Project",
    id(source = caller),
    columns(name(ty = "String", list_by)),
    delete = "soft_without_queries"
)]
pub struct ProjectRepo {
    #[allow(dead_code)]
    pool: PgPool,
}

impl ProjectRepo {
    pub fn new(pool: &PgPool) -> Self {
        Self { pool: pool.clone() }
    }

    pub async fn list_all(&self) -> Result<Vec<Project>, es_entity::RepoFault> {
        const PAGE_SIZE: usize = 100;
        let mut all = Vec::new();
        let mut query = PaginatedQueryArgs {
            first: PAGE_SIZE,
            after: None,
        };

        loop {
            let result = self
                .list_by_created_at(query, ListDirection::Descending)
                .await?;
            let (entities, next) = result.into_parts();
            all.extend(
                entities
                    .into_iter()
                    .filter(|project| !project.is_archived()),
            );
            let Some(next) = next else { break };
            query = next;
        }

        Ok(all)
    }
}
