-- What the suite works on, made anew before each run.
SET client_min_messages = warning;
DROP SCHEMA IF EXISTS other CASCADE;
DROP TABLE IF EXISTS users, posts, later, here, once CASCADE;
DROP TYPE IF EXISTS mood, place CASCADE;
DROP DOMAIN IF EXISTS cents CASCADE;
CREATE TYPE mood AS ENUM ('sad', 'so_so');
CREATE TYPE place AS (name text, at int4);
CREATE DOMAIN cents AS int8 CHECK (VALUE >= 0);
CREATE TABLE users (id bigserial PRIMARY KEY, name text NOT NULL CHECK (name <> ''), email text CONSTRAINT users_email_key UNIQUE, age int4, mood mood);
CREATE TABLE posts (id bigserial PRIMARY KEY, author bigint REFERENCES users, body text);
CREATE TABLE later (author bigint REFERENCES users DEFERRABLE INITIALLY DEFERRED);
CREATE SCHEMA other;
CREATE TABLE here AS SELECT 'public'::text AS v;
CREATE TABLE other.here AS SELECT 'other'::text AS v;
CREATE OR REPLACE PROCEDURE commits() LANGUAGE plpgsql AS $$ BEGIN INSERT INTO users (name, email) VALUES ('p1', 'p1'); COMMIT; END $$;
