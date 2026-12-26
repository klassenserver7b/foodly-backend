// @generated automatically by diesel-cli

diesel::table! {
    users (id) {
        id -> BigInt,
        name -> Text,
        email -> Citext,
        password_hash -> Text,
        profile_picture -> Nullable<Text>,
        created_at -> Timestamptz,
        disabled_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    tags (id) {
        id -> Text,
        svg -> Nullable<Text>,
        name -> Text,
        icon -> Nullable<Text>,
    }
}

diesel::table! {
    /// Old tag ids (as `tag_token_key`) mapped to the tag they were renamed to (Foodly-FE #764).
    tag_aliases (old_id_lower) {
        old_id_lower -> Text,
        new_id -> Text,
    }
}

diesel::table! {
    ingredients (id) {
        id -> BigInt,
        name -> Text,
        name_plural -> Nullable<Text>,
        weight_plural -> Nullable<Bool>,
        category -> Text,
        density_g_per_ml -> Nullable<Numeric>,
        piece_weight_g -> Nullable<Numeric>,
        kcal_100g -> Nullable<Numeric>,
        fat_100g -> Nullable<Numeric>,
        carbs_100g -> Nullable<Numeric>,
        sugar_100g -> Nullable<Numeric>,
        protein_100g -> Nullable<Numeric>,
        fiber_100g -> Nullable<Numeric>,
        salt_100g -> Nullable<Numeric>,
        nutrition_source -> Nullable<Text>,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
        saturated_fat_100g -> Nullable<Numeric>,
    }
}

diesel::table! {
    ingredient_aliases (id) {
        id -> BigInt,
        ingredient_id -> BigInt,
        alias -> Text,
    }
}

diesel::table! {
    ingredient_unit_weights (ingredient_id, unit) {
        ingredient_id -> BigInt,
        unit -> Text,
        grams -> Numeric,
    }
}

diesel::table! {
    images (id) {
        id -> BigInt,
        hash -> Text,
        name -> Nullable<Text>,
        owner_id -> Nullable<BigInt>,
        size_bytes -> BigInt,
        uploaded_at -> Timestamptz,
    }
}

diesel::table! {
    recipes (id) {
        id -> BigInt,
        owner_id -> BigInt,
        name -> Text,
        source -> Nullable<Text>,
        time_display -> Nullable<Text>,
        work_minutes -> Nullable<Integer>,
        overall_minutes -> Nullable<Integer>,
        size_number -> Nullable<Numeric>,
        size_text -> Nullable<Text>,
        notes -> Array<Nullable<Text>>,
        main_image_id -> Nullable<BigInt>,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
        nutrition -> Nullable<Jsonb>,
        sync_version -> BigInt,
        size_note -> Nullable<Text>,
    }
}

diesel::table! {
    sections (id) {
        id -> BigInt,
        recipe_id -> BigInt,
        name -> Nullable<Text>,
        position -> Integer,
    }
}

diesel::table! {
    steps (id) {
        id -> BigInt,
        section_id -> BigInt,
        text -> Text,
        position -> Integer,
    }
}

diesel::table! {
    recipe_ingredients (id) {
        id -> BigInt,
        section_id -> BigInt,
        ingredient_id -> Nullable<BigInt>,
        text -> Nullable<Text>,
        amount -> Nullable<Text>,
        amount_prefix -> Nullable<Text>,
        unit -> Nullable<Text>,
        position -> Integer,
        display_name -> Nullable<Text>,
    }
}

diesel::table! {
    recipe_editors (recipe_id, user_id) {
        recipe_id -> BigInt,
        user_id -> BigInt,
        added_at -> Timestamptz,
    }
}

diesel::table! {
    recipe_viewers (recipe_id, user_id) {
        recipe_id -> BigInt,
        user_id -> BigInt,
        added_at -> Timestamptz,
    }
}

diesel::table! {
    recipe_tags (recipe_id, tag_id) {
        recipe_id -> BigInt,
        tag_id -> Text,
        position -> Integer,
    }
}

diesel::table! {
    recipe_images (recipe_id, image_id) {
        recipe_id -> BigInt,
        image_id -> BigInt,
        position -> Integer,
    }
}

diesel::table! {
    user_ratings (recipe_id, user_id) {
        recipe_id -> BigInt,
        user_id -> BigInt,
        rating_quarters -> SmallInt,
    }
}

diesel::table! {
    recipe_notes (recipe_id, user_id) {
        recipe_id -> BigInt,
        user_id -> BigInt,
        text -> Text,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    recipe_comments (id) {
        id -> BigInt,
        recipe_id -> BigInt,
        user_id -> BigInt,
        text -> Text,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    user_categories (id) {
        id -> BigInt,
        user_id -> BigInt,
        name -> Text,
        sort_order -> Nullable<Integer>,
        color -> Text,
        color_light -> Nullable<Text>,
        color_dark -> Nullable<Text>,
    }
}

diesel::table! {
    user_category_recipes (category_id, recipe_id) {
        category_id -> BigInt,
        recipe_id -> BigInt,
        position -> Integer,
        added_by -> BigInt,
        added_at -> Timestamptz,
    }
}

diesel::table! {
    user_category_members (category_id, user_id) {
        category_id -> BigInt,
        user_id -> BigInt,
        role -> Text,
        added_at -> Timestamptz,
    }
}

diesel::table! {
    user_category_groups (category_id, group_id) {
        category_id -> BigInt,
        group_id -> BigInt,
        role -> Text,
        added_at -> Timestamptz,
    }
}

diesel::table! {
    refresh_tokens (id) {
        id -> BigInt,
        user_id -> BigInt,
        token_hash -> Text,
        expires_at -> Timestamptz,
        created_at -> Timestamptz,
        family_id -> Text,
        family_expires_at -> Timestamptz,
        used_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    ws_tickets (id) {
        id -> BigInt,
        user_id -> BigInt,
        ticket -> Uuid,
        expires_at -> Timestamptz,
        used -> Bool,
    }
}

diesel::table! {
    shopping_lists (id) {
        id -> BigInt,
        user_id -> Nullable<BigInt>,
        group_id -> Nullable<BigInt>,
        name -> Text,
        version -> BigInt,
        created_by -> Nullable<BigInt>,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
        category_order -> Nullable<Array<Text>>,
    }
}

diesel::table! {
    shopping_list_items (id) {
        id -> BigInt,
        list_id -> BigInt,
        position -> Integer,
        name -> Text,
        ingredient_id -> Nullable<BigInt>,
        category -> Text,
        amount -> Nullable<Numeric>,
        unit -> Nullable<Text>,
        note -> Nullable<Text>,
        checked -> Bool,
        checked_by -> Nullable<BigInt>,
        checked_at -> Nullable<Timestamptz>,
        created_by -> Nullable<BigInt>,
        created_at -> Timestamptz,
        manual -> Bool,
    }
}

diesel::table! {
    shopping_list_item_sources (item_id, recipe_id) {
        item_id -> BigInt,
        recipe_id -> BigInt,
        meal_plan_entry_id -> Nullable<BigInt>,
        amount -> Nullable<Numeric>,
        unit -> Nullable<Text>,
    }
}

diesel::table! {
    meal_plan_entries (id) {
        id -> BigInt,
        user_id -> Nullable<BigInt>,
        group_id -> Nullable<BigInt>,
        date -> Date,
        meal -> Text,
        position -> Integer,
        recipe_id -> Nullable<BigInt>,
        text -> Nullable<Text>,
        servings -> Nullable<Numeric>,
        created_by -> Nullable<BigInt>,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
        slot_id -> Nullable<BigInt>,
    }
}

diesel::table! {
    meal_slots (id) {
        id -> BigInt,
        user_id -> Nullable<BigInt>,
        group_id -> Nullable<BigInt>,
        name -> Text,
        icon -> Text,
        color -> Text,
        position -> Integer,
        time -> Nullable<Text>,
        default_servings -> Nullable<Numeric>,
        standard_meal -> Nullable<Text>,
    }
}

diesel::table! {
    groups (id) {
        id -> BigInt,
        name -> Text,
        owner_id -> BigInt,
    }
}

diesel::table! {
    group_members (group_id, user_id) {
        group_id -> BigInt,
        user_id -> BigInt,
        added_at -> Timestamptz,
    }
}

diesel::table! {
    recipe_groups (recipe_id, group_id) {
        recipe_id -> BigInt,
        group_id -> BigInt,
        role -> Text,
        added_at -> Timestamptz,
    }
}

diesel::table! {
    recipe_public_links (id) {
        id -> BigInt,
        recipe_id -> BigInt,
        token -> Text,
        created_by -> Nullable<BigInt>,
        created_at -> Timestamptz,
        expires_at -> Nullable<Timestamptz>,
        revoked_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    category_public_links (id) {
        id -> BigInt,
        category_id -> BigInt,
        token -> Text,
        created_by -> Nullable<BigInt>,
        created_at -> Timestamptz,
        expires_at -> Nullable<Timestamptz>,
        revoked_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    share_invites (id) {
        id -> BigInt,
        recipe_id -> Nullable<BigInt>,
        category_id -> Nullable<BigInt>,
        role -> Text,
        token -> Text,
        created_by -> Nullable<BigInt>,
        created_at -> Timestamptz,
        expires_at -> Nullable<Timestamptz>,
        revoked_at -> Nullable<Timestamptz>,
        max_uses -> Nullable<Integer>,
    }
}

diesel::table! {
    share_invite_uses (invite_id, user_id) {
        invite_id -> BigInt,
        user_id -> BigInt,
        accepted_at -> Timestamptz,
    }
}

// Views from migration 036, not emitted by `diesel print-schema`: every share
// of a recipe through a category, and the role of a user on a category.
diesel::table! {
    recipe_category_shares (recipe_id, category_id) {
        recipe_id -> BigInt,
        category_id -> BigInt,
        group_id -> Nullable<BigInt>,
        role -> Text,
    }
}

diesel::table! {
    category_access (category_id, user_id) {
        category_id -> BigInt,
        user_id -> BigInt,
        role -> Text,
    }
}

// The rows of `user_category_recipes` that count; `rank` is the role the
// category passes on (2 editor, 1 viewer, `NULL` nothing).
diesel::table! {
    category_active_recipes (category_id, recipe_id) {
        category_id -> BigInt,
        recipe_id -> BigInt,
        position -> Integer,
        owner_id -> BigInt,
        added_by -> BigInt,
        added_at -> Timestamptz,
        rank -> Nullable<Integer>,
    }
}

// View from migration 036, not emitted by `diesel print-schema`: the
// effective role (`owner`, `editor`, `viewer`) of a user on a recipe.
diesel::table! {
    recipe_access (recipe_id, user_id) {
        recipe_id -> BigInt,
        user_id -> BigInt,
        role -> Text,
        since -> Timestamptz,
    }
}

// View from migration 019: the same without shared categories.
diesel::table! {
    recipe_base_access (recipe_id, user_id) {
        recipe_id -> BigInt,
        user_id -> BigInt,
        role -> Text,
        since -> Timestamptz,
    }
}

diesel::table! {
    invite_codes (code) {
        code -> Text,
        created_at -> Timestamptz,
        note -> Nullable<Text>,
        used_by -> Nullable<BigInt>,
        used_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    image_releases (image_id, released_at) {
        image_id -> BigInt,
        released_at -> Timestamptz,
    }
}

diesel::table! {
    image_uploaders (image_id, user_id) {
        image_id -> BigInt,
        user_id -> BigInt,
    }
}

// Foreign-key relations used by DSL joins in the codebase.
diesel::joinable!(meal_plan_entries -> meal_slots (slot_id));
diesel::joinable!(recipe_ingredients -> sections (section_id));
diesel::joinable!(recipe_ingredients -> ingredients (ingredient_id));
diesel::joinable!(recipe_images -> images (image_id));
diesel::joinable!(invite_codes -> users (used_by));
diesel::joinable!(ingredient_aliases -> ingredients (ingredient_id));
diesel::joinable!(ingredient_unit_weights -> ingredients (ingredient_id));

diesel::allow_tables_to_appear_in_same_query!(
    users,
    tags,
    tag_aliases,
    ingredients,
    ingredient_aliases,
    ingredient_unit_weights,
    images,
    recipes,
    sections,
    steps,
    recipe_ingredients,
    recipe_editors,
    recipe_viewers,
    recipe_tags,
    recipe_images,
    recipe_notes,
    recipe_comments,
    user_ratings,
    user_categories,
    user_category_recipes,
    user_category_members,
    user_category_groups,
    refresh_tokens,
    ws_tickets,
    groups,
    group_members,
    recipe_groups,
    recipe_access,
    recipe_base_access,
    recipe_category_shares,
    category_access,
    category_active_recipes,
    recipe_public_links,
    category_public_links,
    share_invites,
    share_invite_uses,
    invite_codes,
    image_uploaders,
    image_releases,
);

diesel::allow_tables_to_appear_in_same_query!(meal_plan_entries, meal_slots);
