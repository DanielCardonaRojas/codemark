interface IFoo
{
    void Run();
}

class Runner : IFoo
{
    public void Run()
    {
        var a = 1;
    }

    void IFoo.Run()
    {
        var b = 2;
    }
}
