using System.Collections.Concurrent;
using System.Net;
using System.Text;
using Irisqo.Client;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Hosting;

namespace Shop.Tests;

public sealed class IrisqoSchedulesTests
{
    [Test]
    public async Task EveryScheduleIsDeclaredAndARefusedOneDoesNotHoldTheOthersBack()
    {
        var irisqo = new Irisqo();
        var services = Services(irisqo)
            .AddIrisqoSchedule("refused", IrisqoJob.Post("http://shop/a").Cron("not a rule"))
            .AddIrisqoSchedule("daily", IrisqoJob.Post("http://shop/b").Cron("0 6 * * *"))
            .AddIrisqoSchedule("hourly", IrisqoJob.Post("http://shop/c").Cron("0 * * * *"))
            .BuildServiceProvider();
        var hosted = services.GetServices<IHostedService>().OfType<BackgroundService>().Single();

        await hosted.StartAsync(CancellationToken.None);
        await hosted.ExecuteTask!.WaitAsync(TimeSpan.FromSeconds(5));

        await Assert.That(irisqo.Declared.Keys.Order().ToArray()).IsEquivalentTo(["daily", "hourly", "refused"]);
        await Assert.That(irisqo.Declared["refused"]).IsEqualTo(HttpStatusCode.BadRequest);
    }

    [Test]
    public async Task AScheduleDeclaredTwiceIsRefusedAtRegistration()
    {
        var services = new ServiceCollection().AddIrisqoSchedule("daily", IrisqoJob.Post("http://shop/a").Cron("0 6 * * *"));

        await Assert.That(() => services.AddIrisqoSchedule("daily", IrisqoJob.Post("http://shop/a").Cron("0 7 * * *")))
            .Throws<InvalidOperationException>();
    }

    [Test]
    public async Task AScheduleIsMadeFromTheServicesAtStart()
    {
        var irisqo = new Irisqo();
        var services = Services(irisqo)
            .AddSingleton(new ReportOptions("30 5 * * *", "Europe/Berlin"))
            .AddIrisqoSchedule("daily", sp =>
            {
                var o = sp.GetRequiredService<ReportOptions>();
                return IrisqoJob.Post("http://shop/b").Cron(o.Cron).TimeZone(o.TimeZone);
            })
            .BuildServiceProvider();
        var hosted = services.GetServices<IHostedService>().OfType<BackgroundService>().Single();

        await hosted.StartAsync(CancellationToken.None);
        await hosted.ExecuteTask!.WaitAsync(TimeSpan.FromSeconds(5));

        await Assert.That(irisqo.Bodies["daily"]).Contains("\"cron\":\"30 5 * * *\"").And.Contains("\"tz\":\"Europe/Berlin\"");
    }

    [Test]
    public async Task AScheduleWithoutItsRuleStopsTheStart()
    {
        var irisqo = new Irisqo();
        var services = Services(irisqo)
            .AddSingleton(new ReportOptions(null!, "Europe/Berlin"))
            .AddIrisqoSchedule("daily", sp => IrisqoJob.Post("http://shop/b").Cron(sp.GetRequiredService<ReportOptions>().Cron))
            .BuildServiceProvider();
        var hosted = services.GetServices<IHostedService>().Single();

        await Assert.That(() => hosted.StartAsync(CancellationToken.None)).Throws<ArgumentNullException>();
        await Assert.That(irisqo.Declared).IsEmpty();
    }

    private sealed record ReportOptions(string Cron, string TimeZone);

    private static IServiceCollection Services(Irisqo irisqo) => new ServiceCollection()
        .AddLogging()
        .AddSingleton(new IrisqoClient(new HttpClient(irisqo) { BaseAddress = new Uri("http://irisqo/") }));

    /// <summary>Takes every schedule but one whose rule is not cron: that one it refuses with 400.</summary>
    private sealed class Irisqo : HttpMessageHandler
    {
        public ConcurrentDictionary<string, HttpStatusCode> Declared { get; } = new();
        public ConcurrentDictionary<string, string> Bodies { get; } = new();

        protected override async Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken ct)
        {
            var id = request.RequestUri!.Segments[^1];
            var body = Bodies[id] = await request.Content!.ReadAsStringAsync(ct);
            var status = body.Contains("not a rule") ? HttpStatusCode.BadRequest : HttpStatusCode.Created;
            Declared[id] = status;
            return new HttpResponseMessage(status)
            {
                Content = new StringContent($$"""{"id":1,"key":"{{id}}","schedule_id":"{{id}}"}""", Encoding.UTF8, "application/json"),
            };
        }
    }
}
