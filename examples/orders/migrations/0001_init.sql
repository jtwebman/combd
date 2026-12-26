CREATE TABLE users (
    id uuid PRIMARY KEY,
    email text NOT NULL CONSTRAINT users_email_taken UNIQUE,
    password_hash text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE sessions (
    token uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES users ON DELETE CASCADE,
    expires_at timestamptz NOT NULL
);

CREATE TYPE product_status AS ENUM ('draft', 'on_sale', 'retired');

CREATE TABLE products (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name text NOT NULL,
    price numeric(12, 2) NOT NULL CONSTRAINT products_price_positive CHECK (price > 0),
    weight_kg double precision,
    tags text[] NOT NULL DEFAULT '{}',
    status product_status NOT NULL DEFAULT 'draft',
    stock integer NOT NULL DEFAULT 0 CONSTRAINT products_stock_left CHECK (stock >= 0),
    details jsonb NOT NULL DEFAULT '{}',
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE photos (
    product_id bigint PRIMARY KEY REFERENCES products ON DELETE CASCADE,
    content_type text NOT NULL,
    bytes bytea NOT NULL
);

CREATE TYPE order_status AS ENUM ('open', 'paid', 'expired');

CREATE TABLE orders (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES users,
    status order_status NOT NULL DEFAULT 'open',
    total numeric(14, 2) NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    paid_at timestamptz
);

CREATE TABLE order_items (
    order_id uuid NOT NULL REFERENCES orders ON DELETE CASCADE,
    product_id bigint NOT NULL REFERENCES products,
    quantity integer NOT NULL CHECK (quantity > 0),
    price numeric(12, 2) NOT NULL,
    PRIMARY KEY (order_id, product_id)
);

CREATE INDEX orders_open ON orders (created_at) WHERE status = 'open';
