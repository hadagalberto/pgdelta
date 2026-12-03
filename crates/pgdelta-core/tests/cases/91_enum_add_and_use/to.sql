CREATE TYPE m AS ENUM ('a', 'b', 'c');
CREATE TABLE t (x m DEFAULT 'c');
