using System.Text.Json;
using Irisqo.Client;

namespace Shop.Tests;

public sealed class IrisqoJobTests
{
    [Test]
    public async Task ABuiltJobIsWrittenInSnakeCaseWithoutAbsentFields()
    {
        IrisqoJob job = IrisqoJob.Post("http://shop/activities/order-confirm", new { OrderId = 7 })
            .Key("order-7-confirm")
            .Retry(IrisqoRetry.Exponential(10, 15, 3600))
            .Timeout(TimeSpan.FromSeconds(30))
            .Callback(IrisqoCallback.Relay("http://shop/activities/order-receipt"));

        var json = JsonSerializer.Serialize(job, IrisqoJson.Options);

        await Assert.That(json).IsEqualTo(
            """{"url":"http://shop/activities/order-confirm","body":{"orderId":7},"key":"order-7-confirm","retry":{"policy":"exponential","count":10,"delay":15,"max_delay":3600},"timeout":30000,"callback":{"url":"http://shop/activities/order-receipt","mode":"relay"}}""");
    }

    [Test]
    public async Task EnumsAreWrittenAsTheNamesIrisqoKnows()
    {
        IrisqoJob job = IrisqoJob.Post("http://shop/a")
            .Retry(IrisqoRetry.Fibonacci(5, 2))
            .Callback(IrisqoCallback.Webhook("http://shop/hook") with { Types = [IrisqoCallbackType.Completed, IrisqoCallbackType.Cancelled] });

        var json = JsonSerializer.Serialize(job, IrisqoJson.Options);

        await Assert.That(json).IsEqualTo(
            """{"url":"http://shop/a","retry":{"policy":"fibonacci","count":5,"delay":2},"callback":{"url":"http://shop/hook","mode":"webhook","types":["irisqo.job.completed","irisqo.job.cancelled"]}}""");
        await Assert.That(() => JsonSerializer.Deserialize<IrisqoRetry>("""{"policy":1,"count":1}""", IrisqoJson.Options)).Throws<JsonException>();
    }

    [Test]
    public async Task EachMethodSetsItsNameAndPostLeavesTheDefault()
    {
        IrisqoJob post = IrisqoJob.Post("http://shop/a");
        IrisqoJob get = IrisqoJob.Get("http://shop/a");
        IrisqoJob put = IrisqoJob.Put("http://shop/a", new { OrderId = 7 });
        IrisqoJob delete = IrisqoJob.Delete("http://shop/a");

        await Assert.That(post.Method).IsNull();
        await Assert.That(get.Method).IsEqualTo("GET");
        await Assert.That(put.Method).IsEqualTo("PUT");
        await Assert.That(put.Body!.Value.GetRawText()).IsEqualTo("""{"orderId":7}""");
        await Assert.That(delete.Method).IsEqualTo("DELETE");
        await Assert.That(get.Body).IsNull();
    }

    [Test]
    public async Task DelayAndAtReplaceEachOther()
    {
        var at = DateTimeOffset.UnixEpoch.AddYears(60);

        IrisqoJob delayed = IrisqoJob.Post("http://shop/a").At(at).Delay(TimeSpan.FromSeconds(1.5));
        IrisqoJob timed = IrisqoJob.Post("http://shop/a").Delay(TimeSpan.FromSeconds(5)).At(at);

        await Assert.That(delayed.Delay).IsEqualTo(2);
        await Assert.That(delayed.At).IsNull();
        await Assert.That(timed.At).IsEqualTo(at);
        await Assert.That(timed.Delay).IsNull();
    }

    [Test]
    public async Task JobsFromOneTemplateKeepTheirOwnKeys()
    {
        var template = IrisqoJob.Post("http://shop/a");
        var first = template.Key("first");
        var second = template.Key("second");

        await Assert.That(first.Key).IsEqualTo("first");
        await Assert.That(second.Key).IsEqualTo("second");
        await Assert.That(template.Key).IsNull();
    }

    [Test]
    public async Task SchedulesFromOneTemplateKeepTheirOwnZones()
    {
        var template = IrisqoJob.Post("http://shop/a").Cron("0 6 * * *");
        var berlin = template.TimeZone("Europe/Berlin");
        var london = template.TimeZone("Europe/London");

        await Assert.That(berlin.TimeZone).IsEqualTo("Europe/Berlin");
        await Assert.That(london.TimeZone).IsEqualTo("Europe/London");
        await Assert.That(template.TimeZone).IsNull();
    }
}
