use axum::Router;

pub mod admin;
pub mod admin_ingredients;
pub mod auth;
pub mod catalogs;
pub mod categories;
pub mod category_links;
pub mod category_recipes;
pub mod category_sharing;
pub mod etag;
pub mod groups;
pub mod health;
pub mod images;
pub mod import;
pub mod meal_plan;
pub mod meal_slots;
pub mod recipes;
pub mod shopping;
pub mod users;

pub fn router() -> Router<crate::AppState> {
    Router::new()
        .nest("/recipes", recipes::router())
        .nest("/invites", recipes::invites_router())
        .nest("/tags", catalogs::tags_router())
        .nest("/ingredients", catalogs::ingredients_router())
        .nest("/categories", categories::router())
        .nest("/users", users::router())
        .nest("/import", import::router())
        .nest("/groups", groups::router())
        .nest("/meal-plan", meal_plan::router())
        .nest("/shopping-lists", shopping::router())
        .nest("/admin", admin::router())
}
