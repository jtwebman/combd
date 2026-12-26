CREATE TYPE room AS ENUM ('garden', 'library', 'attic');

CREATE TABLE guests (
    id bigserial PRIMARY KEY,
    name text NOT NULL CONSTRAINT guests_name_key UNIQUE
);

CREATE TABLE bookings (
    room room NOT NULL,
    day date NOT NULL,
    guest bigint NOT NULL REFERENCES guests,
    CONSTRAINT one_a_day PRIMARY KEY (room, day)
);
