use super::*;

#[tokio::test]
async fn home_assistant_control_and_states() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"changed": []})));
    let o = opts(&m).allow_private_hosts(true);
    let ins = |extra: Vec<(&str, FlowValue)>| {
        let mut v = vec![("ha_token", secret("ha-token")), ("base_url", t("http://192.168.0.10:8123"))];
        v.extend(extra);
        inp(v)
    };
    let d = data(run_with(o.clone(), "HomeAssistantControl", "api_run_model", ins(vec![("default_action", t("turn_on")), ("default_entity_id", t("light.kitchen"))])).await.unwrap());
    assert!(d.get_text().contains("changed"));
    let r = get(&m, 0);
    assert_eq!(r.url, "http://192.168.0.10:8123/api/services/light/turn_on");
    assert_eq!(r.header_value("authorization"), Some("Bearer ha-token"));
    assert_eq!(body(&r), json!({"entity_id": "light.kitchen"}));
    // the tool path (agent arguments) and a private URL by default
    let FlowValue::Tools(tools) = run_with(o.clone(), "HomeAssistantControl", "api_build_tool", ins(vec![])).await.unwrap() else { panic!() };
    assert_eq!(tools[0].name(), "home_assistant_control");
    m.push(json_ok(json!([])));
    tools[0].call(json!({"action": "toggle", "entity_id": "switch.fan"}), &Default::default()).await.unwrap();
    assert_eq!(get(&m, 1).url, "http://192.168.0.10:8123/api/services/switch/toggle");
    let d = data(run(&MockTransport::new(), "HomeAssistantControl", "api_run_model", ins(vec![])).await.unwrap());
    assert!(d.get_text().contains("SSRF Protection"));
    // path injection through the entity id
    let d = data(run_with(o.clone(), "HomeAssistantControl", "api_run_model", ins(vec![("default_entity_id", t("light/../../x.y"))])).await.unwrap());
    assert!(d.get_text().contains("invalid"));

    let m = MockTransport::new();
    m.push(json_ok(json!([{"entity_id": "light.a", "state": "on"}, {"entity_id": "sensor.b", "state": "1"}])));
    let d = data(run_with(opts(&m).allow_private_hosts(true), "ListHomeAssistantStates", "api_run_model", ins(vec![("filter_domain", t("light"))])).await.unwrap());
    assert_eq!(d.data["result"].as_array().unwrap().len(), 1);
    assert_eq!(get(&m, 0).url, "http://192.168.0.10:8123/api/states");
}

#[tokio::test]
async fn plivo_olivya_icosa() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"phone_number": "+14155551234", "carrier": {"name": "X"}})));
    let d = data(run(&m, "PlivoLookupNumberComponent", "output", inp(vec![("auth_id", secret("MAID123")), ("auth_token", secret("tok-1")), ("number", t("+14155551234")), ("type", t("carrier"))])).await.unwrap());
    assert_eq!(d.data["value"]["carrier"]["name"], "X");
    let r = get(&m, 0);
    assert_eq!(r.url, "https://lookup.plivo.com/v1/Number/+14155551234?type=carrier");
    assert_eq!(r.header_value("authorization"), Some("Basic TUFJRDEyMzp0b2stMQ=="));
    let m = MockTransport::new();
    m.push(MockResponse::text(403, "forbidden tok-1"));
    let d = data(run(&m, "PlivoLookupNumberComponent", "output", inp(vec![("auth_id", secret("MAID123")), ("auth_token", secret("tok-1")), ("number", t("+1415"))])).await.unwrap());
    let s = d.data["value"].to_string();
    assert!(s.contains("HTTP error occurred") && !s.contains("tok-1"), "{s}");

    let m = MockTransport::new();
    m.push(json_ok(json!({"message": "call fired", "request_uuid": "u"})));
    m.push(json_ok(json!({"message": "message(s) queued", "message_uuid": ["m"]})));
    let creds = || vec![("auth_id", secret("MAID123")), ("auth_token", secret("tok"))];
    let mut call = creds();
    call.extend([("from_number", t("+1111")), ("to_number", t("+2222")), ("answer_url", t("https://ex.com/a.xml")), ("answer_method", t("post"))]);
    run(&m, "PlivoMakeCallComponent", "output", inp(call)).await.unwrap();
    let r = get(&m, 0);
    assert_eq!(r.url, "https://api.plivo.com/v1/Account/MAID123/Call/");
    assert_eq!(body(&r), json!({"from": "+1111", "to": "+2222", "answer_url": "https://ex.com/a.xml", "answer_method": "POST"}));
    let mut sms = creds();
    sms.extend([("src", t("+1111")), ("dst", t("+2222<+3333")), ("text", t("hi"))]);
    run(&m, "PlivoSendSMSComponent", "output", inp(sms)).await.unwrap();
    let r = get(&m, 1);
    assert_eq!(r.url, "https://api.plivo.com/v1/Account/MAID123/Message/");
    assert_eq!(body(&r), json!({"src": "+1111", "dst": "+2222<+3333", "text": "hi", "type": "sms"}));

    let m = MockTransport::new();
    m.push(json_ok(json!({"ok": 1})));
    run(&m, "OlivyaComponent", "output", inp(vec![("api_key", t("olivya-key")), ("from_number", t("+1")), ("to_number", t("+2")), ("first_message", t("Hello"))])).await.unwrap();
    let r = get(&m, 0);
    assert_eq!(r.url, "https://phone.olivya.io/create_zap_call");
    assert_eq!(r.header_value("authorization"), Some("olivya-key"));
    assert_eq!(body(&r), json!({"variables": {"first_message": "Hello", "system_prompt": null, "conversation_history": null}, "from_number": "+1", "to_number": "+2"}));

    let m = MockTransport::new();
    m.push(json_ok(json!({"prompt": "optimized", "finalReasons": [["r1", 0.5], ["r2", 0.1]]})));
    m.push(json_ok(json!({"prompt": "optimized", "finalReasons": [["r1", 0.5], ["r2", 0.1]]})));
    let ins = || inp(vec![("prompt", t("p")), ("openai_api_key", secret("sk-open")), ("username", t("u")), ("password", secret("pw")), ("model_name", t("gpt-4o"))]);
    let FlowValue::Message(msg) = run(&m, "Combinatorial Reasoner", "optimized_prompt", ins()).await.unwrap() else { panic!() };
    assert_eq!(msg.text, "optimized");
    let d = data(run(&m, "Combinatorial Reasoner", "reasons", ins()).await.unwrap());
    assert_eq!(d.data["value"], json!(["r1", "r2"]));
    let r = get(&m, 0);
    assert_eq!(r.url, "https://cr-api.icosacomputing.com/cr/langflow");
    assert_eq!(r.header_value("authorization"), Some("Basic dTpwdw=="));
    assert_eq!(body(&r), json!({"prompt": "p", "apiKey": "sk-open", "model": "gpt-4o"}));
}

#[tokio::test]
async fn langwatch_evaluator() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"status": "processed", "score": 0.9})));
    let d = data(run(&m, "LangWatchEvaluator", "evaluation_result", inp(vec![("evaluator_name", t("langevals/exact_match")), ("api_key", secret("lw-key")), ("input", t("i")), ("output", t("o")), ("contexts", t("a,b"))])).await.unwrap());
    assert_eq!(d.data["score"], 0.9);
    let r = get(&m, 0);
    assert_eq!(r.url, "https://app.langwatch.ai/api/evaluations/langevals/exact_match/evaluate");
    assert_eq!(r.header_value("x-auth-token"), Some("lw-key"));
    assert_eq!(body(&r), json!({"data": {"input": "i", "output": "o", "expected_output": "", "contexts": ["a", "b"]}, "settings": {}}));
    let d = data(run(&m, "LangWatchEvaluator", "evaluation_result", inp(vec![("evaluator_name", t("../admin")), ("api_key", secret("k"))])).await.unwrap());
    assert!(d.data["error"].as_str().unwrap().contains("not found"));
    let m = MockTransport::new();
    m.push(MockResponse::text(500, "boom lw-key"));
    let d = data(run(&m, "LangWatchEvaluator", "evaluation_result", inp(vec![("evaluator_name", t("x")), ("api_key", secret("lw-key"))])).await.unwrap());
    assert!(d.data["error"].as_str().unwrap().starts_with("Evaluation error") && !d.data["error"].as_str().unwrap().contains("lw-key"));
}

#[tokio::test]
async fn youtube_components() {
    let key = || ("api_key", secret("yt-key"));
    let m = MockTransport::new();
    m.push(json_ok(json!({"items": [{"id": "vid1", "snippet": {"title": "T", "description": "D", "channelId": "C", "channelTitle": "CT", "publishedAt": "2024", "thumbnails": {"default": {"url": "http://t/d.jpg"}}, "tags": ["a", "b"], "categoryId": "22"}, "statistics": {"viewCount": "10", "likeCount": "2"}, "contentDetails": {"duration": "PT1H2M3S", "caption": "true", "definition": "hd"}}]})));
    let tb = table(run(&m, "YouTubeVideoDetailsComponent", "video_data", inp(vec![("video_url", t("https://youtu.be/vid1?t=3")), key()])).await.unwrap());
    let row = &tb.rows[0];
    assert_eq!((row["video_id"].clone(), row["view_count"].clone(), row["duration"].clone(), row["has_captions"].clone()), (json!("vid1"), json!(10), json!("01:02:03"), json!(true)));
    assert_eq!((row["tags"].clone(), row["tags_count"].clone(), row["thumbnail_default"].clone()), (json!("a, b"), json!(2), json!("http://t/d.jpg")));
    let r = get(&m, 0);
    assert_eq!(r.url, "https://www.googleapis.com/youtube/v3/videos?part=snippet%2Cstatistics%2CcontentDetails&id=vid1&key=yt-key");
    let m = MockTransport::new();
    m.push(json_ok(json!({"items": []})));
    assert_eq!(table(run(&m, "YouTubeVideoDetailsComponent", "video_data", inp(vec![("video_url", t("x")), key()])).await.unwrap()).rows[0]["error"], "Video not found");
    let m = MockTransport::new();
    m.push(MockResponse::text(403, "quota exceeded yt-key"));
    let e = table(run(&m, "YouTubeVideoDetailsComponent", "video_data", inp(vec![("video_url", t("x")), key()])).await.unwrap()).rows[0]["error"].as_str().unwrap().to_owned();
    assert!(e.contains("403") && !e.contains("yt-key"));

    // channel from a handle: search first, then channels.list with statistics
    let m = MockTransport::new();
    m.push(json_ok(json!({"items": [{"id": {"channelId": "UCabc"}}]})));
    m.push(json_ok(json!({"items": [{"snippet": {"title": "Chan", "description": "", "publishedAt": "2020", "thumbnails": {"default": {"url": "u"}}}, "statistics": {"viewCount": "5", "subscriberCount": "7", "videoCount": "1"}, "brandingSettings": {"channel": {"title": "B"}}}]})));
    let tb = table(run(&m, "YouTubeChannelComponent", "channel_df", inp(vec![("channel_url", t("https://www.youtube.com/@rustlang")), key()])).await.unwrap());
    assert_eq!(tb.rows[0]["subscriber_count"], 7);
    assert_eq!(tb.rows[0]["channel_id"], "UCabc");
    assert_eq!(tb.rows[0]["country"], "Not specified");
    assert!(get(&m, 0).url.contains("search?part=id&q=rustlang&type=channel&maxResults=1"));
    assert!(get(&m, 1).url.contains("channels?part=snippet%2CcontentDetails%2Cstatistics%2CbrandingSettings&id=UCabc"));

    // comments: paging, replies and metrics
    let m = MockTransport::new();
    let thread = |id: &str| json!({"snippet": {"topLevelComment": {"id": id, "snippet": {"authorDisplayName": "A", "textDisplay": "hi", "publishedAt": "p", "updatedAt": "u", "likeCount": 3}}, "totalReplyCount": 1}, "replies": {"comments": [{"id": format!("{id}.r"), "snippet": {"authorDisplayName": "B", "textDisplay": "re", "publishedAt": "p", "likeCount": 1}}]}});
    m.push(json_ok(json!({"items": [thread("c1")], "nextPageToken": "NEXT"})));
    m.push(json_ok(json!({"items": [thread("c2")]})));
    let tb = table(run(&m, "YouTubeCommentsComponent", "comments", inp(vec![("video_url", t("https://www.youtube.com/watch?v=VID")), key(), ("max_results", t("4")), ("include_replies", t("true"))])).await.unwrap());
    assert_eq!(tb.rows.len(), 4);
    assert_eq!(tb.rows[1]["parent_comment_id"], "c1");
    assert_eq!(tb.rows[0]["reply_count"], 1);
    assert!(get(&m, 1).url.contains("&pageToken=NEXT"));
    assert!(get(&m, 0).url.contains("videoId=VID"));

    // search with per-video statistics; trending with region/category codes
    let m = MockTransport::new();
    m.push(json_ok(json!({"items": [{"id": {"videoId": "v9"}, "snippet": {"title": "S", "description": "", "publishedAt": "p", "channelTitle": "C", "thumbnails": {"default": {"url": "th"}}}}]})));
    m.push(json_ok(json!({"items": [{"statistics": {"viewCount": "99", "likeCount": "1"}, "contentDetails": {"duration": "PT5M"}}]})));
    let tb = table(run(&m, "YouTubeSearchComponent", "results", inp(vec![("query", t("rust lang")), key(), ("max_results", t("1")), ("order", t("date"))])).await.unwrap());
    assert_eq!((tb.rows[0]["view_count"].clone(), tb.rows[0]["duration"].clone()), (json!(99), json!("PT5M")));
    assert_eq!(get(&m, 0).url, "https://www.googleapis.com/youtube/v3/search?part=id%2Csnippet&q=rust+lang&maxResults=1&order=date&type=video&key=yt-key");
    let m = MockTransport::new();
    m.push(json_ok(json!({"items": [{"id": "t1", "snippet": {"title": "T", "description": "", "channelId": "c", "channelTitle": "ct", "publishedAt": "p", "thumbnails": {}}, "statistics": {"viewCount": "5"}, "contentDetails": {"duration": "PT45S", "licensedContent": true}}]})));
    let tb = table(run(&m, "YouTubeTrendingComponent", "trending_videos", inp(vec![key(), ("region", t("Japan")), ("category", t("Music")), ("max_results", t("5"))])).await.unwrap());
    assert_eq!((tb.rows[0]["duration"].clone(), tb.rows[0]["url"].clone(), tb.rows[0]["licensed_content"].clone()), (json!("00:45"), json!("https://www.youtube.com/watch?v=t1"), json!(true)));
    assert_eq!(get(&m, 0).url, "https://www.googleapis.com/youtube/v3/videos?part=snippet%2Cstatistics%2CcontentDetails&chart=mostPopular&regionCode=JP&maxResults=5&videoCategoryId=10&key=yt-key");
}
