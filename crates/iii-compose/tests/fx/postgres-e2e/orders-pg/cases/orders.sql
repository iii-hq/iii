-- The table, the rows and the login of the cases. Each case has its own order: the
-- cases run in file order on the same rows.
CREATE TABLE orders (id text PRIMARY KEY, item text NOT NULL, qty integer NOT NULL);
INSERT INTO orders VALUES
  ('o-1', 'tea', 2),
  ('o-2', 'coffee', 1),
  ('o-3', 'milk', 6),
  ('o-4', 'sugar', 1);

CREATE ROLE orders_app LOGIN PASSWORD 'orders_app';
GRANT SELECT, INSERT, UPDATE, DELETE ON orders TO orders_app;
