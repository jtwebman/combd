CREATE TABLE parcels (
    code text PRIMARY KEY,
    goes_to text NOT NULL
);
CREATE TABLE stops (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    parcel text NOT NULL REFERENCES parcels (code),
    place text NOT NULL
);
