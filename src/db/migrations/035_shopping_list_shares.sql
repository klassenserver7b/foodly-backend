-- What each recipe contributes to a shopping list item (Foodly-FE #886), so a recipe can be taken off the list again.

-- The amount as sent, before merging. Both NULL = without an amount, or unknown (sources from before this migration).
-- Three more decimals than the item: 0.3333 kg takes the 333.3 g off again that it added, not 333 g.
ALTER TABLE shopping_list_item_sources ADD COLUMN IF NOT EXISTS amount NUMERIC(15,6) CHECK (amount > 0);
ALTER TABLE shopping_list_item_sources ADD COLUMN IF NOT EXISTS unit TEXT;

-- Whether something without a recipe went into the item. Filled once, along with the column: an item that loses its
-- sources later (its recipe was deleted) must not turn manual on the next start.
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = current_schema() AND table_name = 'shopping_list_items' AND column_name = 'manual'
    ) THEN
        ALTER TABLE shopping_list_items ADD COLUMN manual BOOLEAN NOT NULL DEFAULT false;
        UPDATE shopping_list_items i SET manual = true
        WHERE NOT EXISTS (SELECT 1 FROM shopping_list_item_sources s WHERE s.item_id = i.id);
    END IF;
END $$;
