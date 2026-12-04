//! Projects: the folders conversations and tasks work in.

use sqlx::types::Json;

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

    /// Replaces a project's settings.
    pub async fn set_project_settings(
        &self,
        id: &ProjectId,
        settings: &serde_json::Value,
    ) -> Result<(), StoreError> {
        let result = logged(
            "updating project settings",
            sqlx::query(
                "UPDATE projects SET settings = ?, updated_at = ? WHERE id = ?",
            )
            .bind(Json(settings))
            .bind(now_ms())
            .bind(id)
            .execute(&self.pool)
            .await,
        )?;
        if result.rows_affected() == 0 {
            tracing::warn!("project {} not found for a settings update", id);
            return Err(StoreError::NotFound(format!("project {id}")));
        }
        Ok(())
    }

    /// Removes a project with its conversations and their chat items.
    pub async fn delete_project(
        &self,
        id: &ProjectId,
    ) -> Result<(), StoreError> {
        logged(
            "deleting a project",
            sqlx::query("DELETE FROM projects WHERE id = ?")
                .bind(id)
                .execute(&self.pool)
                .await,
        )?;
        tracing::info!("deleted project {}", id);
        Ok(())
    }
}
