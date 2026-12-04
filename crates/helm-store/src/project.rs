//! Projects: the folders conversations and tasks work in.

use crate::{Store, StoreError, logged, now_ms};
use helm_protocol::model::{NewProject, Project, ProjectId};

impl Store {
    /// Adds a project.
    pub async fn create_project(
        &self,
        new: NewProject,
    ) -> Result<Project, StoreError> {
        let path = new.path.to_str().ok_or_else(|| {
            StoreError::InvalidPath(new.path.display().to_string())
        })?;
        let now = now_ms();
        let id = ProjectId::random();
        let project = logged(
            "creating a project",
            sqlx::query_as::<_, Project>(
                "INSERT INTO projects
                     (id, path, name, color, settings, created_at, updated_at)
                 VALUES (?, ?, ?, ?, '{}', ?, ?)
                 RETURNING *",
            )
            .bind(&id)
            .bind(path)
            .bind(&new.name)
            .bind(&new.color)
            .bind(now)
            .bind(now)
            .fetch_one(&self.pool)
            .await,
        )?;
        tracing::info!("created project {} at {}", project.id, path);
        Ok(project)
    }

    /// Every project, by name.
    pub async fn list_projects(&self) -> Result<Vec<Project>, StoreError> {
        logged(
            "listing projects",
            sqlx::query_as(
                "SELECT * FROM projects ORDER BY name COLLATE NOCASE",
            )
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// One project, if it exists.
    pub async fn project(
        &self,
        id: &ProjectId,
    ) -> Result<Option<Project>, StoreError> {
        logged(
            "reading a project",
            sqlx::query_as("SELECT * FROM projects WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await,
        )
    }
}
