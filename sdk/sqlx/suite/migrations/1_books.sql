-- Two statements, a `;` in text, and a function with its own.
CREATE TABLE books (id bigserial PRIMARY KEY, title text NOT NULL DEFAULT 'a;b');
CREATE FUNCTION book_count() RETURNS bigint LANGUAGE plpgsql AS $$
BEGIN
    RETURN (SELECT count(*) FROM books);
END;
$$;
CREATE FUNCTION twice(n int) RETURNS int BEGIN ATOMIC SELECT 1; SELECT n * 2; END;
INSERT INTO books (title) VALUES ('one'), ('two');
