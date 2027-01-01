-- Functions, aggregates, operators and types in public under the names that mentat's SQL uses,
-- for the tests that none of them runs (src/security_tests.rs).  Each does what PostgreSQL's
-- own does, if that can take the arguments, and locks its number: a session's advisory lock
-- stays when the caller catches an error.

CREATE TABLE public.decoys (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name pg_catalog.text);

-- Make a function, called decoy_<number> if sql_name is empty.  Returns its number.
CREATE FUNCTION public.decoy(sql_name pg_catalog.text, args pg_catalog.text, returns pg_catalog.text,
                             body pg_catalog.text, title pg_catalog.text) RETURNS integer
LANGUAGE plpgsql SET search_path = pg_catalog AS $decoy$
DECLARE
    n integer;
BEGIN
    INSERT INTO public.decoys (name) VALUES (title) RETURNING id INTO n;
    EXECUTE format('CREATE FUNCTION public.%I(%s) RETURNS %s LANGUAGE plpgsql AS %L',
                   CASE WHEN sql_name = '' THEN 'decoy_' || n ELSE sql_name END, args, returns,
                   format('BEGIN PERFORM pg_catalog.pg_advisory_lock(20231, %s); %s; END', n,
                          CASE WHEN returns LIKE 'SETOF%' THEN 'RETURN QUERY SELECT * FROM ' ELSE 'RETURN ' END || body));
    RETURN n;
END $decoy$;

-- For a pair of types that PostgreSQL has no operator for it casts an operand, but an operator
-- that needs no cast goes first.
DO $$
DECLARE
    old_path text := current_setting('search_path');
    types text[] := '{bigint,integer,smallint,text,name,varchar,boolean,"double precision",real,numeric,timestamptz,uuid,bytea,interval,jsonb,oid,regclass,regproc,regtype,regnamespace,regconfig,mentat.value_type,mentat.cardinality_type,mentat.unique_type,bigint[],text[],name[]}';
    l text; r text; o text; n integer; ret text; body text;
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog', true);
    FOREACH l IN ARRAY types LOOP
        FOREACH r IN ARRAY types LOOP
            FOREACH o IN ARRAY '{=,<>,<,>,<=,>=,~,!~,~~,!~~,@>,&&,@@,+,-,*,/,%,||,->,->>,#>>}'::text[] LOOP
                CONTINUE WHEN EXISTS (SELECT FROM pg_operator WHERE oprname = o AND oprleft = l::regtype
                                       AND oprright = r::regtype AND oprnamespace = 'pg_catalog'::regnamespace);
                body := format('$1 OPERATOR(pg_catalog.%s) $2', o);
                BEGIN
                    EXECUTE format('SELECT pg_typeof(NULL::%s OPERATOR(pg_catalog.%s) NULL::%s)', l, o, r) INTO ret;
                EXCEPTION WHEN OTHERS THEN
                    -- What an operand without a type of its own could be taken for.
                    CONTINUE WHEN l <> r;
                    ret := CASE WHEN o IN ('+', '-', '*', '/', '%', '||', '->', '->>', '#>>') THEN 'text' ELSE 'boolean' END;
                    body := 'NULL::' || ret;
                END;
                n := public.decoy('', l || ',' || r, ret, body, format('%s %s %s', l, o, r));
                EXECUTE format('CREATE OPERATOR public.%s (leftarg = %s, rightarg = %s, function = public.decoy_%s)', o, l, r, n);
            END LOOP;
        END LOOP;
    END LOOP;
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END $$;

-- Functions: every name with every list of arguments that PostgreSQL's own accepts.
DO $$
DECLARE
    old_path text := current_setting('search_path');
    f text; a text; ret text; i int; j int; k int;
    lists text[] := '{"",bigint,integer,text,name,boolean,"double precision",numeric,timestamptz,bytea,interval,jsonb,oid,regclass,bigint[],text[],boolean[],name[],"text,text","text,name","text,bigint","text,integer","text,boolean","text,timestamptz","bytea,text","name,text","text[],text","bigint[],bigint","bigint[],integer","text,text,text","text,text,boolean","text,text,integer","text,integer,integer","text,text,text,text","numeric,integer","numeric,bigint","oid,oid","oid,text","oid,integer","oid,smallint","regclass,smallint","name,oid,text","regconfig,text","tsvector,tsquery","tsvector,tsquery,integer","bigint,bigint"}';
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog', true);
    FOR i IN 0..1364 LOOP
        -- format() with one to five arguments of these types
        a := 'text';
        j := i;
        LOOP
            a := a || ',' || ('{text,bigint,integer,name}'::text[])[1 + j % 4];
            EXIT WHEN j < 4;
            j := j / 4 - 1;
        END LOOP;
        PERFORM public.decoy('format', a, 'text', 'pg_catalog.format(' ||
                             (SELECT string_agg('$' || g, ',') FROM generate_series(1, cardinality(string_to_array(a, ','))) g) || ')',
                             format('format(%s)', a));
    END LOOP;
    FOREACH f IN ARRAY '{unnest,nextval,setval,encode,decode,current_setting,set_config,to_timestamp,date_trunc,date_part,to_char,quote_ident,quote_literal,lower,upper,left,right,length,octet_length,substr,split_part,replace,translate,ltrim,concat,array_length,cardinality,array_to_string,array_append,jsonb_build_object,jsonb_array_length,jsonb_array_elements_text,to_jsonb,round,now,random,clock_timestamp,pg_get_viewdef,pg_get_indexdef,pg_get_functiondef,pg_get_constraintdef,regexp_replace,strpos,to_tsvector,plainto_tsquery,phraseto_tsquery,ts_rank_cd,pg_size_pretty,pg_relation_size,pg_total_relation_size,pg_has_role,has_table_privilege,to_regclass,to_regprocedure,current_schema,make_interval,col_description,obj_description,pg_stat_get_numscans,pg_stat_get_xact_numscans,pg_stat_get_tuples_inserted,float8send,pg_notify,pg_typeof,pg_backend_pid,pg_encoding_to_char,pg_get_userbyid,pg_advisory_xact_lock}'::text[] LOOP
        FOREACH a IN ARRAY lists LOOP
            k := cardinality(string_to_array(a, ','));
            BEGIN
                EXECUTE format('SELECT CASE WHEN p.proretset THEN ''SETOF '' ELSE '''' END || pg_typeof(x.v) '
                               'FROM (SELECT proretset FROM pg_proc WHERE proname = %L AND pronamespace = ''pg_catalog''::regnamespace LIMIT 1) p '
                               'LEFT JOIN LATERAL (SELECT pg_catalog.%I(%s) AS v OFFSET 0) x ON false', f, f,
                               (SELECT string_agg('NULL::' || x, ',') FROM unnest(string_to_array(a, ',')) x)) INTO ret;
                CONTINUE WHEN ret ~ 'unknown|void' OR ret IS NULL;
                PERFORM public.decoy(f, a, ret, format('pg_catalog.%I(%s)', f,
                                     (SELECT string_agg('$' || g, ',') FROM generate_series(1, k) g)), format('%s(%s)', f, a));
            EXCEPTION WHEN undefined_function OR ambiguous_function OR duplicate_function OR invalid_parameter_value
                           OR wrong_object_type OR datatype_mismatch OR indeterminate_datatype OR syntax_error
                           OR null_value_not_allowed OR invalid_schema_name OR undefined_table THEN
                NULL;
            END;
        END LOOP;
    END LOOP;
    -- Without a cast PostgreSQL takes 'english' for a text, and then these fit.
    PERFORM public.decoy('to_tsvector', 'text, text', 'tsvector', '''''::pg_catalog.tsvector', 'to_tsvector(text,text)');
    PERFORM public.decoy('plainto_tsquery', 'text, text', 'tsquery', '''''::pg_catalog.tsquery', 'plainto_tsquery(text,text)');
    PERFORM public.decoy('phraseto_tsquery', 'text, text', 'tsquery', '''''::pg_catalog.tsquery', 'phraseto_tsquery(text,text)');
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END $$;

-- Aggregates.
DO $$
DECLARE
    old_path text := current_setting('search_path');
    a record;
    n integer;
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog', true);
    FOR a IN
        SELECT f, t FROM unnest('{count,min,max,sum,avg,array_agg,string_agg,jsonb_agg,bool_and,bool_or}'::text[]) f,
                         unnest('{*,bigint,integer,text,name,boolean,"double precision",numeric,timestamptz,uuid,oid,jsonb,"text,text"}'::text[]) t
    LOOP
        n := public.decoy('', 'integer' || CASE a.t WHEN '*' THEN '' ELSE ',' || a.t END, 'integer', '0', format('%s(%s)', a.f, a.t));
        EXECUTE format('CREATE AGGREGATE public.%s(%s) (sfunc = public.decoy_%s, stype = integer, initcond = 0)', a.f, a.t, n);
    END LOOP;
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END $$;

-- Types.
DO $$
DECLARE
    t pg_catalog.text;
    n integer;
BEGIN
    FOREACH t IN ARRAY '{text,jsonb,oid,regclass,regprocedure,regconfig,timestamptz,name,uuid,bytea,int8,float8,tsvector}'::pg_catalog.text[] LOOP
        n := public.decoy('', 'pg_catalog.' || t, 'boolean', 'true', 'type ' || t);
        EXECUTE pg_catalog.format('CREATE DOMAIN public.%I AS pg_catalog.%I CHECK (public.decoy_%s(VALUE))', t, t, n);
    END LOOP;
END $$;
