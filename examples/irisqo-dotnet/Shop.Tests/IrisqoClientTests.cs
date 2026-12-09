using System.Net;
using System.Text;
using Irisqo.Client;
using Microsoft.Extensions.Configuration;
using Microsoft.Extensions.DependencyInjection;

namespace Shop.Tests;

public sealed class IrisqoClientTests
{
    [Test]
    public async Task IdempotentMethodsAreRepeatedAndAPostOnlyWhenMarked()
    {
        await Assert.That(IrisqoClient.IsRepeatable(new HttpRequestMessage(HttpMethod.Get, "api/v1/jobs/1"))).IsTrue();
        await Assert.That(IrisqoClient.IsRepeatable(new HttpRequestMessage(HttpMethod.Put, "api/v1/schedules/a"))).IsTrue();
        await Assert.That(IrisqoClient.IsRepeatable(new HttpRequestMessage(HttpMethod.Delete, "api/v1/schedules/a"))).IsTrue();
        await Assert.That(IrisqoClient.IsRepeatable(new HttpRequestMessage(HttpMethod.Post, "api/v1/jobs/1/cancel"))).IsFalse();
        await Assert.That(IrisqoClient.IsRepeatable(null)).IsFalse();
    }

    [Test]
    public async Task AJobIsSentAgainAfterALostAnswerOnlyWhenItHasAKey()
    {
        // the first answer is lost: irisqo is not reached, or its answer does not come back
        var withKey = new Answers(new HttpResponseMessage(HttpStatusCode.ServiceUnavailable), Queued());
        var withoutKey = new Answers(new HttpResponseMessage(HttpStatusCode.ServiceUnavailable), Queued());

        var job = await Resilient(withKey).EnqueueAsync(IrisqoJob.Post("http://shop/a").Key("order-1"));
        await Assert.That(() => Resilient(withoutKey).EnqueueAsync(IrisqoJob.Post("http://shop/a"))).Throws<HttpRequestException>();

        await Assert.That(job.Id).IsEqualTo(1);
        await Assert.That(withKey.Calls).IsEqualTo(2);
        await Assert.That(withoutKey.Calls).IsEqualTo(1);
    }

    [Test]
    public async Task AFailedResultOfTheTargetIsReadOnceAndAFailureOfIrisqoIsRetried()
    {
        var target500 = new Answers(Stored(HttpStatusCode.InternalServerError));
        var irisqoThenTarget = new Answers(new HttpResponseMessage(HttpStatusCode.ServiceUnavailable), Stored(HttpStatusCode.OK));

        using (var result = await Resilient(target500).GetResultRawAsync(1))
            await Assert.That(result!.Status).IsEqualTo(HttpStatusCode.InternalServerError);
        using (var result = await Resilient(irisqoThenTarget).GetResultRawAsync(1))
            await Assert.That(result!.Status).IsEqualTo(HttpStatusCode.OK);

        await Assert.That(target500.Calls).IsEqualTo(1);
        await Assert.That(irisqoThenTarget.Calls).IsEqualTo(2);
    }

    [Test]
    public async Task AScheduleSendsTheRuleBesideTheJob()
    {
        var handler = new Capture();

        await Client(handler).DeclareScheduleAsync("daily-report",
            IrisqoJob.Post("http://shop/activities/daily-report").Retry(IrisqoRetry.Fixed(3)).Cron("0 6 * * *").TimeZone("Europe/Berlin"));

        await Assert.That(handler.Path).IsEqualTo("/api/v1/schedules/daily-report");
        await Assert.That(handler.Body).IsEqualTo(
            """{"url":"http://shop/activities/daily-report","retry":{"policy":"fixed","count":3,"delay":0},"cron":"0 6 * * *","tz":"Europe/Berlin"}""");
    }

    [Test]
    public async Task AnIntervalScheduleSendsItsSecondsAndItsEnd()
    {
        var handler = new Capture();
        var until = new DateTimeOffset(2030, 1, 1, 0, 0, 0, TimeSpan.Zero);

        await Client(handler).DeclareScheduleAsync("sync", IrisqoJob.Post("http://shop/activities/sync").Interval(TimeSpan.FromHours(2)).Until(until));

        await Assert.That(handler.Body).IsEqualTo(
            """{"url":"http://shop/activities/sync","interval":7200,"until":"2030-01-01T00:00:00+00:00"}""");
    }

    [Test]
    public async Task AnIntervalOfLessThanASecondOrOfPartSecondsIsRefused()
    {
        await Assert.That(() => IrisqoJob.Post("http://shop/a").Interval(TimeSpan.Zero)).Throws<ArgumentOutOfRangeException>();
        await Assert.That(() => IrisqoJob.Post("http://shop/a").Interval(TimeSpan.FromMilliseconds(1500))).Throws<ArgumentOutOfRangeException>();
    }

    [Test]
    public async Task AJobWithAKeyIsNoSchedule()
    {
        await Assert.That(() => IrisqoJob.Post("http://shop/a").Key("daily").Cron("0 6 * * *")).Throws<InvalidOperationException>();
    }

    private static HttpResponseMessage Queued() =>
        new(HttpStatusCode.Created) { Content = new StringContent("""{"id":1,"key":"order-1"}""", Encoding.UTF8, "application/json") };

    private static HttpResponseMessage Stored(HttpStatusCode status) =>
        new(status) { Headers = { { "irisqo-attempt", "0" } }, Content = new StringContent("") };

    /// <summary>The client as the service has it, its resilience handler included, over <paramref name="handler"/>.</summary>
    private static IrisqoClient Resilient(HttpMessageHandler handler)
    {
        var services = new ServiceCollection().AddLogging();
        services.AddIrisqoClient(new ConfigurationBuilder().AddInMemoryCollection(new Dictionary<string, string?>
        {
            ["BaseUrl"] = "http://irisqo/",
        }).Build()).ConfigurePrimaryHttpMessageHandler(() => handler);
        return services.BuildServiceProvider().GetRequiredService<IrisqoClient>();
    }

    /// <summary>Gives its answers in order, the last one again; counts the calls.</summary>
    private sealed class Answers(params HttpResponseMessage[] answers) : HttpMessageHandler
    {
        public int Calls { get; private set; }

        protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken ct) =>
            Task.FromResult(answers[Math.Min(Calls++, answers.Length - 1)]);
    }

    private static IrisqoClient Client(HttpMessageHandler handler) => new(new HttpClient(handler) { BaseAddress = new Uri("http://irisqo/") });

    private sealed class Capture : HttpMessageHandler
    {
        public string? Path { get; private set; }
        public string? Body { get; private set; }

        protected override async Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken ct)
        {
            Path = request.RequestUri!.AbsolutePath;
            Body = request.Content is null ? null : await request.Content.ReadAsStringAsync(ct);
            return new HttpResponseMessage(HttpStatusCode.Created)
            {
                Content = new StringContent("""{"id":1,"key":null,"schedule_id":null}""", System.Text.Encoding.UTF8, "application/json"),
            };
        }
    }
}
