//! The quickstart's tool, which the README shows too, on arguments its schema allows.

#[allow(dead_code)]
mod quickstart {
    include!("../src/main.rs");

    /// A sum the result cannot hold is a failed call: a panic in a debug build and a wrong number
    /// in a release build are not answers to a model.
    #[tokio::test]
    async fn adding_past_the_largest_integer_is_a_failed_call() {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let sum = Adder.call(Add { a: i64::MAX, b: 1 }, Cx::for_test(&harness)).await;
        assert!(sum.is_err(), "{sum:?}");
        harness.shutdown().await;
    }
}
