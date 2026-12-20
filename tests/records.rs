//! Typed records on every store: the suite in `support/records.rs`, run on SQLite and on
//! PostgreSQL.

#![cfg(all(feature = "records", any(feature = "sqlite", feature = "testing")))]

mod support;

/// Runs each named test of the suite on SQLite, and on PostgreSQL as an ignored test that fails
/// when its server is not set.
macro_rules! on_each_store {
    ($($name:ident),* $(,)?) => {$(
        mod $name {
            #[cfg(feature = "sqlite")]
            #[test]
            fn on_sqlite() {
                crate::support::records::$name(&crate::support::sqlite());
            }

            #[cfg(feature = "testing")]
            #[test]
            #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
            fn on_postgres() {
                crate::support::records::$name(&crate::support::postgres());
            }
        }
    )*};
}

on_each_store!(
    every_column_type_round_trips,
    a_time_spec_is_kept_to_the_nanosecond_in_two_columns_and_a_key,
    a_time_spec_compares_and_orders_as_its_seconds_then_nanoseconds,
    an_index_on_an_instant_serves_its_comparisons,
    a_timestamp_keeps_microseconds_in_the_store_own_type,
    an_instant_past_9999_is_refused,
    a_filter_finer_than_a_timestamp_keeps_its_meaning,
    the_store_clock_is_an_instant_both_kinds_keep,
    the_store_clock_is_one_instant_per_transaction,
    an_instant_with_one_of_its_two_columns_empty_is_refused,
    a_column_named_as_an_instant_nanoseconds_is_refused,
    an_old_instant_layout_is_schema_lacking_until_a_copy,
    a_copy_converts_nanoseconds_since_1970_into_either_kind,
    a_copy_converts_unix_seconds_into_either_kind,
    a_copy_converts_between_the_two_kinds,
    a_copy_refusing_an_instant_names_its_row_and_value,
    a_refusal_naming_a_row_carries_its_whole_key,
    a_nested_instant_is_kept_whole_flattened_or_not,
    plain_sql_writes_both_kinds_from_the_clock_and_from_parameters,
    add_column_adds_each_column_of_an_instant,
    an_assigned_key_follows_insertion_and_is_never_reused,
    a_copy_keeps_assigned_keys_and_assigns_past_them,
    a_flattened_field_is_a_column_per_field,
    turning_flatten_on_and_off_is_a_copy_step,
    in_select_asks_sql_for_the_values_and_composes,
    a_partial_index_holds_the_rows_its_filter_answers,
    declared_objects_are_made_at_open_and_outlive_a_copy,
    a_nested_field_is_one_bytes_column,
    update_if_with_a_stale_revision_is_a_conflict,
    every_filter_operator_answers_the_same_rows,
    a_filter_naming_an_unknown_column_is_usage_before_anything_is_sent,
    a_table_from_a_run_time_schema_round_trips_values,
    key_columns_the_caller_names_outside_the_record,
    add_column_fills_the_rows_already_there_with_the_default,
    a_copy_step_converts_every_row,
    a_copy_step_that_cannot_convert_a_row_refuses_and_keeps_it,
    a_table_made_by_someone_else_is_checked_and_left_alone,
    a_field_named_revision_is_the_record_own,
    two_schemas_share_a_database_and_step_on_their_own,
    an_existing_database_is_adopted_and_steps_on,
    an_adopted_table_of_other_column_types_is_refused,
    a_files_location_is_not_opened_as_a_database,
    a_write_spans_attached_schemas_atomically,
    attach_brings_a_newer_version_up_and_leaves_the_same_one,
    a_table_of_a_schema_not_attached_is_refused,
    attach_keeps_each_table_with_its_schema,
    sql_runs_in_the_records_transaction,
    a_record_tx_runs_within_a_database_transaction,
    retire_refuses_tables_holding_rows_unless_told,
    retire_drops_tables_bookkeeping_and_counters,
    retire_refuses_a_schema_open_in_this_store,
    retire_leaves_other_schemas_tables_alone,
    delete_where_counts_and_moves_the_revision_once,
    a_copied_table_ends_as_a_made_and_an_adopted_one,
    a_copy_refuses_to_drop_what_the_old_table_held,
    a_name_in_other_case_is_not_another_table,
    retire_never_drops_a_table_counted_for_another_schema_in_other_case,
    a_copy_from_a_name_in_other_case_is_refused,
    a_copy_in_place_can_change_the_letter_case_of_its_own_table,
    a_write_whose_statement_failed_does_not_answer_ok,
    retire_refuses_while_a_table_outside_refers_to_one,
    delete_where_refuses_no_criteria_and_delete_all_empties,
    a_declared_object_changes_only_with_the_version,
    in_select_text_stays_inside_its_parentheses,
    in_select_text_is_held_to_what_its_store_reads_one_way,
    an_assigned_key_field_round_trips_the_record_whole,
    an_assigned_key_field_follows_insertion_and_is_never_reused,
    a_key_given_in_the_field_is_kept_and_assigned_past,
    an_assigned_key_field_is_a_whole_integer_field_of_the_record,
    a_copy_keeps_an_assigned_key_field_and_its_position,
    a_copy_into_an_assigned_key_field_refuses_a_row_keyed_0,
);

/// Runs each named test of the suite on SQLite only: PostgreSQL's columns are typed, so a
/// `BIGINT` never holds a real number, and its `timestamptz` is not an integer.
macro_rules! on_sqlite {
    ($($name:ident),* $(,)?) => {$(
        #[cfg(feature = "sqlite")]
        mod $name {
            #[test]
            fn on_sqlite() {
                crate::support::records::$name(&crate::support::sqlite());
            }
        }
    )*};
}

on_sqlite!(
    a_real_in_an_instant_column_is_refused_outside_a_copy,
    a_table_not_strict_holding_an_instant_is_schema_lacking_until_a_copy,
    an_integer_is_read_as_microseconds_only_with_its_range_check,
);

/// On SQLite one writer holds the database from its first statement, so writers never cross.
#[cfg(feature = "testing")]
mod a_retried_write_leaves_its_sql_done_once {
    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn on_postgres() {
        crate::support::records::a_retried_write_leaves_its_sql_done_once(
            &crate::support::postgres(),
        );
    }
}

/// On SQLite one writer holds the database from its first statement, so writers never cross.
#[cfg(feature = "testing")]
mod writers_crossing_two_tables_both_finish {
    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn on_postgres() {
        crate::support::records::writers_crossing_two_tables_both_finish(
            &crate::support::postgres(),
        );
    }
}

/// On SQLite one writer holds the database from its first statement, so writers never cross.
#[cfg(feature = "testing")]
mod a_contended_statement_let_go_still_runs_the_write_again {
    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn on_postgres() {
        crate::support::records::a_contended_statement_let_go_still_runs_the_write_again(
            &crate::support::postgres(),
        );
    }
}

/// On SQLite one writer holds the database from its first statement, so writers never cross.
#[cfg(feature = "testing")]
mod a_removal_and_a_write_of_one_table_never_deadlock {
    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn on_postgres() {
        crate::support::records::a_removal_and_a_write_of_one_table_never_deadlock(
            &crate::support::postgres(),
        );
    }
}
