-- The tables, the rows and the login of the cases. Each driver has its own rows.
CREATE TABLE orders (id text PRIMARY KEY, item text NOT NULL, qty integer NOT NULL, updated_at timestamptz);
INSERT INTO orders SELECT driver || '-' || n, 'tea', n
  FROM unnest(ARRAY['pg', 'js']) driver, generate_series(1, 4) n;
CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
  IF NEW.qty < 1 THEN RAISE EXCEPTION 'an order of nothing'; END IF;
  NEW.updated_at = now();
  RETURN NEW;
END $$;
CREATE TRIGGER touch BEFORE INSERT OR UPDATE ON orders FOR EACH ROW EXECUTE FUNCTION touch();
CREATE TABLE stock (item text PRIMARY KEY, qty integer NOT NULL CHECK (qty >= 0));
INSERT INTO stock VALUES ('tea', 100);
CREATE TABLE prices (sku text PRIMARY KEY, n integer);
CREATE INDEX prices_n ON prices (n);
INSERT INTO prices VALUES ('a', 1), ('b', 2), ('c', 3);
CREATE TABLE sessions (id text PRIMARY KEY, expires timestamptz NOT NULL);
INSERT INTO sessions VALUES ('s-1', '2099-01-01');
CREATE TABLE customers (id integer PRIMARY KEY, name text);
INSERT INTO customers VALUES (1, 'Alice'), (2, 'Bob');
CREATE TABLE sales (id integer PRIMARY KEY, customer integer REFERENCES customers);

CREATE ROLE shop_app LOGIN PASSWORD 'shop_app';
GRANT CREATE ON SCHEMA public TO shop_app;
GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON ALL TABLES IN SCHEMA public TO shop_app;
ALTER TABLE prices OWNER TO shop_app;
