-- Test fixture: unmodified `pg_dump --schema-only` output (pg_dump 18.7,
-- server PostgreSQL 17.12) of tests/cases/45_mixed_kitchen_sink/to.sql,
-- taken from the CI artifact pg-dumps-17 of run 47117190384. Owners and
-- privileges are included. Used by tests/pg_dump_input.rs.
--
-- PostgreSQL database dump
--

\restrict sOGGXlaiioRevmM9Nngqdi5LCgSnIf1A0jd75AEjGtVBJzLAIGquZUbP5gTe1Wt

-- Dumped from database version 17.12 (Debian 17.12-1.pgdg13+1)
-- Dumped by pg_dump version 18.7 (Ubuntu 18.7-1.pgdg26.04+5)

SET statement_timeout = 0;
SET lock_timeout = 0;
SET idle_in_transaction_session_timeout = 0;
SET transaction_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET xmloption = content;
SET client_min_messages = warning;
SET row_security = off;

--
-- Name: finance; Type: SCHEMA; Schema: -; Owner: postgres
--

CREATE SCHEMA finance;


ALTER SCHEMA finance OWNER TO postgres;

--
-- Name: public; Type: SCHEMA; Schema: -; Owner: postgres
--

-- *not* creating schema, since initdb creates it


ALTER SCHEMA public OWNER TO postgres;

--
-- Name: SCHEMA public; Type: COMMENT; Schema: -; Owner: postgres
--

COMMENT ON SCHEMA public IS '';


--
-- Name: pg_trgm; Type: EXTENSION; Schema: -; Owner: -
--

CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA finance;


--
-- Name: EXTENSION pg_trgm; Type: COMMENT; Schema: -; Owner: 
--

COMMENT ON EXTENSION pg_trgm IS 'text similarity measurement and index searching based on trigrams';


SET default_tablespace = '';

SET default_table_access_method = heap;

--
-- Name: accounts; Type: TABLE; Schema: finance; Owner: postgres
--

CREATE TABLE finance.accounts (
    id bigint NOT NULL,
    owner text NOT NULL,
    balance numeric(10,2) DEFAULT 0
);


ALTER TABLE finance.accounts OWNER TO postgres;

--
-- Name: accounts_id_seq; Type: SEQUENCE; Schema: finance; Owner: postgres
--

ALTER TABLE finance.accounts ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME finance.accounts_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: transactions; Type: TABLE; Schema: finance; Owner: postgres
--

CREATE TABLE finance.transactions (
    id bigint NOT NULL,
    account_id bigint,
    amount numeric(10,2),
    posted_at timestamp with time zone DEFAULT now()
);


ALTER TABLE finance.transactions OWNER TO postgres;

--
-- Name: transactions_id_seq; Type: SEQUENCE; Schema: finance; Owner: postgres
--

ALTER TABLE finance.transactions ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME finance.transactions_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: audit_log; Type: TABLE; Schema: public; Owner: postgres
--

CREATE TABLE public.audit_log (
    account_id bigint,
    note text,
    severity text
);


ALTER TABLE public.audit_log OWNER TO postgres;

--
-- Name: accounts accounts_pkey; Type: CONSTRAINT; Schema: finance; Owner: postgres
--

ALTER TABLE ONLY finance.accounts
    ADD CONSTRAINT accounts_pkey PRIMARY KEY (id);


--
-- Name: transactions transactions_amount_check; Type: CHECK CONSTRAINT; Schema: finance; Owner: postgres
--

ALTER TABLE finance.transactions
    ADD CONSTRAINT transactions_amount_check CHECK ((amount <> (0)::numeric)) NOT VALID;


--
-- Name: idx_audit_note; Type: INDEX; Schema: public; Owner: postgres
--

CREATE INDEX idx_audit_note ON public.audit_log USING btree (note);


--
-- Name: idx_audit_severity; Type: INDEX; Schema: public; Owner: postgres
--

CREATE INDEX idx_audit_severity ON public.audit_log USING btree (severity) WHERE (severity IS NOT NULL);


--
-- Name: transactions transactions_account_id_fkey; Type: FK CONSTRAINT; Schema: finance; Owner: postgres
--

ALTER TABLE ONLY finance.transactions
    ADD CONSTRAINT transactions_account_id_fkey FOREIGN KEY (account_id) REFERENCES finance.accounts(id);


--
-- Name: SCHEMA public; Type: ACL; Schema: -; Owner: postgres
--

REVOKE USAGE ON SCHEMA public FROM PUBLIC;


--
-- PostgreSQL database dump complete
--

\unrestrict sOGGXlaiioRevmM9Nngqdi5LCgSnIf1A0jd75AEjGtVBJzLAIGquZUbP5gTe1Wt

