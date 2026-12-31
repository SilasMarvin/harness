//! The quickstart's tool.

#[allow(dead_code)]
mod quickstart {
    include!("../src/main.rs");

    #[tokio::test]
    async fn adding_past_the_largest_integer_is_a_failed_call() {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let sum = Adder.call(Add { a: i64::MAX, b: 1 }, Cx::for_test(&harness)).await;
        assert!(sum.is_err(), "{sum:?}");
        harness.shutdown().await;
    }
}
