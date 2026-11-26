//! Several requests creating the same bucket at once: one creates it and the
//! others are told it already exists (409), never a server error (500). The
//! in-memory store cannot show this; it needs a running gateway with Postgres,
//! and a token it accepts (any signed-in user's). The test makes one bucket
//! with a random name and deletes it again:
//!   CYXCLOUD_TEST_GATEWAY_HTTP=http://127.0.0.1:8180 CYXCLOUD_TEST_TOKEN=... \
//!     cargo test -p cyxcloud-gateway --test bucket_create_race -- --ignored

use futures::future::join_all;

#[tokio::test]
#[ignore = "needs a running gateway: set CYXCLOUD_TEST_GATEWAY_HTTP and CYXCLOUD_TEST_TOKEN"]
async fn simultaneous_creates_of_one_bucket_answer_created_or_exists() {
    let base = std::env::var("CYXCLOUD_TEST_GATEWAY_HTTP")
        .expect("CYXCLOUD_TEST_GATEWAY_HTTP=http://host:port");
    let token = std::env::var("CYXCLOUD_TEST_TOKEN").expect("CYXCLOUD_TEST_TOKEN=<bearer token>");
    let bucket = format!("race-test-{}", uuid::Uuid::new_v4().simple());
    let url = format!("{}/{}", base.trim_end_matches('/'), bucket);
    let client = reqwest::Client::new();

    let answers = join_all((0..8).map(|_| client.put(&url).bearer_auth(&token).send())).await;
    let codes: Vec<u16> = answers
        .into_iter()
        .map(|r| r.expect("gateway answers").status().as_u16())
        .collect();

    let _ = client.delete(&url).bearer_auth(&token).send().await;

    assert_eq!(
        codes.iter().filter(|&&c| c == 200).count(),
        1,
        "one create wins: {codes:?}"
    );
    assert!(
        codes.iter().all(|&c| c == 200 || c == 409),
        "the others are told it exists: {codes:?}"
    );
}
